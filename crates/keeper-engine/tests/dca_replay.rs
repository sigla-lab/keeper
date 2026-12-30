//! Runs `strategies/dca` through the engine, from a file of events.

use std::fmt::Write as _;
use std::sync::{Arc, LazyLock};

use keeper_engine::replay::Replay;
use keeper_engine::{Deployment, Limits, Outcome, Package, Step, Store, Strategy, StrategyHost};
use keeper_events::{EventPayload, Intent, OrderKind};
use keeper_strategy_build::Source;

const MANIFEST: &str = include_str!("../../../strategies/dca/manifest.json");
const PARAMS: &str = include_str!("data/dca-params.json");
const EVENTS: &str = include_str!("data/dca.jsonl");
/// Time of the first event.
const START: u64 = 1_767_225_600_000;

static PACKAGE: LazyLock<Package> = LazyLock::new(|| {
    let component = keeper_strategy_build::component(Source::Package("keeper-strategy-dca"));
    Package::new(MANIFEST, component.expect("the strategy builds")).expect("a valid manifest")
});

fn strategy(limits: Limits) -> Arc<Strategy> {
    let host = StrategyHost::new(limits).expect("wasmtime supports this machine");
    Arc::new(host.compile(&PACKAGE).expect("the strategy loads"))
}

#[test]
fn dca_uses_the_latest_close_while_the_previous_fill_is_missing() {
    use keeper_engine::{Answer, Engine, Envelope, Hash, Origin, StrategyVersion, Write};
    use keeper_events::{
        Candle, CandleInterval, Decimal, MarketClass, MarketInfo, OrderStatus, OrderUpdate,
    };

    let mut engine = Engine::open(Store::in_memory().unwrap()).unwrap();
    let strategy = strategy(Limits::LIVE);
    let params = PACKAGE
        .manifest
        .complete_params(
            r#"{"market":"ETH","amount_per_purchase":"25","total_amount":"100","interval":120}"#,
        )
        .unwrap();
    let envelope = Envelope {
        strategy: StrategyVersion::of(&strategy),
        markets: vec!["ETH".into()],
        allocated_usdc: Decimal::from(100),
        max_leverage: 1,
        max_open_orders: 4,
        max_drawdown_percent: Decimal::from(50),
        params_hash: Hash::of(params.as_bytes()),
    };
    let market = MarketInfo {
        market: "ETH".into(),
        class: MarketClass::Perp,
        size_decimals: 2,
        max_leverage: Some(25),
        mark_price: Some(Decimal::from(100)),
    };
    engine
        .start(
            Origin::Phone,
            "dca",
            START,
            strategy,
            envelope,
            &params,
            vec![market],
            vec![],
        )
        .unwrap();
    let leverage = engine.next_request(START).unwrap().unwrap();
    engine
        .answered(START, leverage.id, Answer::Accepted)
        .unwrap();
    let close = |time, price| {
        EventPayload::CandleClosed(Candle {
            market: "ETH".into(),
            interval: CandleInterval::M1,
            open_time: time - 59_999,
            close_time: time,
            open: price,
            high: price,
            low: price,
            close: price,
            volume: Decimal::ONE,
            trades: 1,
        })
    };
    let first = START + 60_000 - 1;
    engine
        .handle("dca", first, close(first, Decimal::from(100)))
        .unwrap();
    let purchase = engine.next_request(first).unwrap().unwrap();
    let Write::Place(order) = purchase.write else {
        panic!("expected a purchase")
    };
    engine
        .answered(first, purchase.id, Answer::Accepted)
        .unwrap();
    engine
        .handle(
            "dca",
            first,
            EventPayload::OrderUpdate(OrderUpdate {
                order: order.key,
                market: "ETH".into(),
                status: OrderStatus::Filled,
                remaining_size: Decimal::ZERO,
                detail: "filled".into(),
                time: first,
            }),
        )
        .unwrap();

    let next = START + 120_000;
    let EventPayload::CandleClosed(mut unwanted) = close(next - 1, Decimal::from(80)) else {
        unreachable!()
    };
    unwanted.interval = CandleInterval::M5;
    assert!(matches!(
        engine.handle("dca", next - 1, EventPayload::CandleClosed(unwanted)),
        Err(keeper_engine::Error::Unexpected(_))
    ));
    engine
        .handle("dca", next - 1, close(next - 1, Decimal::from(90)))
        .unwrap();
    engine.poll(next).unwrap();
    let purchase = engine.next_request(next).unwrap().unwrap();
    let Write::Place(order) = purchase.write else {
        panic!("expected a purchase")
    };
    let OrderKind::Limit(limit) = order.kind else {
        panic!("expected a limit")
    };
    assert_eq!(limit.price, Decimal::new(9045, 2));
}

fn replay(strategy: Arc<Strategy>) -> (Vec<Step>, Deployment, Store) {
    let mut store = Store::in_memory().unwrap();
    let params = PACKAGE.manifest.complete_params(PARAMS).unwrap();
    let mut deployment = Deployment::create(&mut store, "dca", strategy, &params).unwrap();
    let mut clock = Replay::default();
    let mut steps = Vec::new();
    for line in EVENTS.lines() {
        steps.extend(clock.line(&mut deployment, &mut store, line).unwrap());
    }
    (steps, deployment, store)
}

fn intents(step: &Step) -> &[Intent] {
    match &step.outcome {
        Outcome::Evaluated(intents) => intents,
        Outcome::Controlled { .. } | Outcome::Skipped => panic!("unexpected DCA control"),
        Outcome::Failed(failure) => panic!("event {}: {failure}", step.event.seq),
    }
}

/// Time after the start in seconds, size and limit price of every order.
fn orders(steps: &[Step]) -> Vec<(u64, String, String, String)> {
    steps
        .iter()
        .flat_map(|step| intents(step).iter().map(move |intent| (step, intent)))
        .filter_map(|(step, intent)| match intent {
            Intent::PlaceOrder(order) => {
                let OrderKind::Limit(limit) = &order.kind else {
                    panic!("a trigger order");
                };
                Some((
                    (step.event.time - START) / 1000,
                    order.key.to_string(),
                    order.size.to_string(),
                    limit.price.to_string(),
                ))
            }
            _ => None,
        })
        .collect()
}

#[test]
fn buys_on_schedule_and_skips_what_it_missed() {
    let (steps, deployment, store) = replay(strategy(Limits::LIVE));

    let order = |time: u64, planned: u64, price: &str| {
        let key = format!("buy-{}", START + planned * 1000);
        (time, key, "0.00028".to_owned(), price.to_owned())
    };
    assert_eq!(
        orders(&steps),
        [
            // The first one waits for the first candle.
            order(60, 0, "87937"),
            // Rejected by Hyperliquid, so its money is still there.
            order(300, 300, "87958"),
            // 600 was missed, and is not made up for at 700.
            order(900, 900, "88028"),
            order(1200, 1200, "88064"),
            order(1500, 1500, "88099"),
            // 900 was filled by half. That leaves 12.5, which is not enough for
            // another purchase at 1800.
        ]
    );

    let missed: Vec<_> = steps
        .iter()
        .filter(|step| matches!(step.event.payload, EventPayload::TimerMissed(_)))
        .collect();
    let [missed] = missed.as_slice() else {
        panic!("one timer is missed, not {missed:?}");
    };
    assert_eq!(missed.event.time, START + 700_000);
    assert!(
        matches!(
            intents(missed),
            [Intent::Log(_), Intent::SetTimer(next)] if next.at == START + 900_000
        ),
        "{:?}",
        missed.outcome
    );
    let logged = store.log("dca", missed.event.seq - 1).unwrap();
    assert_eq!(logged[0].event, missed.event, "the log says so, too");

    let last_intents = intents(steps.last().unwrap());
    let state = String::from_utf8(deployment.state().to_vec()).unwrap();
    assert!(state.contains(r#""spent":"87.50""#), "{state}");
    assert!(state.contains(r#""finished":true"#), "{state}");
    assert!(last_intents.iter().all(|intent| !intent.is_outward()));
}

#[test]
fn two_replays_are_the_same_byte_for_byte() {
    let runs = [(); 2].map(|()| {
        let (steps, deployment, store) = replay(strategy(Limits::LIVE));
        let mut text = String::new();
        for step in &steps {
            writeln!(text, "{} {:?}", step.event.time, step.outcome).unwrap();
        }
        let log = store.log("dca", 0).unwrap();
        (text, format!("{log:?}"), deployment.state().to_vec())
    });
    assert!(!runs[0].0.is_empty());
    assert_eq!(runs[0], runs[1]);
}

/// Backs the number in the documentation of `Limits::LIVE`.
#[test]
fn needs_a_small_part_of_the_fuel() {
    let (steps, ..) = replay(strategy(Limits {
        fuel: 1_000_000,
        ..Limits::LIVE
    }));
    steps.iter().map(intents).for_each(drop);
}
