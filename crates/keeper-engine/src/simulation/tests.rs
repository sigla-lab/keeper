use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, LazyLock};

use keeper_events::{
    Candle, CandleInterval, Decimal, Funding, IntentOutcome, MarketClass, MarketInfo, PlaceOrder,
    Position,
};
use keeper_strategy_build::Source;
use serde::Deserialize;
use serde_json::json;

use super::*;
use crate::{
    Approved, Circumstances, Command, Durability, Envelope, Hash, Limits, Loosening, OpenWrites,
    Origin, Package, PauseReason, Refusal, Status, Store, Strategy, StrategyHost, StrategyVersion,
    Tag, Tightening, Verdict, Write,
};

const DCA_MANIFEST: &str = include_str!("../../../../strategies/dca/manifest.json");
const MINUTE: Timestamp = 60_000;
/// When every deployment starts.
const START: Timestamp = 1_767_225_600_000;

fn number(text: &str) -> Decimal {
    text.parse().unwrap()
}

fn compile(manifest: &str, component: Vec<u8>) -> Arc<Strategy> {
    let package = Package::new(manifest, component).unwrap();
    let host = StrategyHost::new(Limits::LIVE).unwrap();
    Arc::new(host.compile(&package).unwrap())
}

fn markets() -> Vec<MarketInfo> {
    vec![MarketInfo {
        market: "BTC".into(),
        class: MarketClass::Perp,
        size_decimals: 5,
        max_leverage: Some(40),
        mark_price: None,
    }]
}

/// Generous limits.
fn envelope(strategy: &Strategy, params: &str) -> Envelope {
    Envelope {
        strategy: StrategyVersion::of(strategy),
        markets: vec!["BTC".into()],
        allocated_usdc: number("1000"),
        max_leverage: 2,
        max_open_orders: 10,
        max_drawdown_percent: number("50"),
        params_hash: Hash::of(params.as_bytes()),
    }
}

/// The candle that opens this many minutes after the start.
fn candle(minute: u64, low: &str, high: &str, close: &str) -> Candle {
    let open_time = START + minute * MINUTE;
    Candle {
        market: "BTC".into(),
        interval: CandleInterval::M1,
        open_time,
        close_time: open_time + MINUTE - 1,
        open: number(close),
        high: number(high),
        low: number(low),
        close: number(close),
        volume: Decimal::ONE,
        trades: 1,
    }
}

fn at_close(candle: Candle) -> Input {
    Input::Event {
        time: candle.close_time,
        payload: EventPayload::CandleClosed(candle),
    }
}

/// A candle in which the price stays where it is.
fn flat(minute: u64, price: &str) -> Input {
    at_close(candle(minute, price, price, price))
}

// ---- DCA ----

static DCA: LazyLock<Arc<Strategy>> = LazyLock::new(|| {
    let component = keeper_strategy_build::component(Source::Package("keeper-strategy-dca"));
    compile(DCA_MANIFEST, component.unwrap())
});

/// Four purchases of 25 USDC, one a minute.
const DCA_PARAMS: &str = r#"{"market":"BTC","amount_per_purchase":"25","total_amount":"100","interval":60,"max_slippage":"0.5"}"#;

fn dca_envelope() -> Envelope {
    Envelope {
        allocated_usdc: number("100"),
        max_leverage: 1,
        max_open_orders: 1,
        ..envelope(&DCA, DCA_PARAMS)
    }
}

fn start_dca(store: Store, envelope: Envelope) -> Simulation {
    let mut engine = Engine::open(store).unwrap();
    engine
        .start(
            Origin::Phone,
            "dca",
            START,
            DCA.clone(),
            envelope,
            DCA_PARAMS,
            markets(),
            vec![],
        )
        .unwrap();
    Simulation::new(
        engine,
        SimulatedVenue::new(markets(), Fees::default()),
        START,
    )
}

/// Ten minutes in which the price goes up by 100 a minute.
fn rising() -> Vec<Input> {
    (0..10)
        .map(|minute| flat(minute, &(87_500 + minute * 100).to_string()))
        .collect()
}

fn run(simulation: &mut Simulation, id: &str, inputs: &[Input]) -> Vec<Step> {
    inputs
        .iter()
        .flat_map(|input| simulation.input(id, input.clone()).unwrap())
        .collect()
}

/// Every rejection the strategy was told of, in order.
fn rejections(simulation: &Simulation, id: &str) -> Vec<(String, String)> {
    let log = simulation.engine.store().log(id, 0).unwrap();
    log.into_iter()
        .filter_map(|entry| match entry.event.payload {
            EventPayload::IntentResult(result) => match result.outcome {
                IntentOutcome::Accepted => None,
                IntentOutcome::Rejected(rejection) => {
                    Some((result.key.to_string(), rejection.code))
                }
            },
            _ => None,
        })
        .collect()
}

/// What counts in the end: the exchange, the ledger and the log agree.
fn assert_consistent(simulation: &Simulation, id: &str) {
    let ledger = simulation.engine.ledger(id).unwrap();
    assert_eq!(
        ledger.markets()["BTC"].holding.size,
        simulation.venue.position("BTC")
    );
    assert_eq!(
        ledger.open_orders().count(),
        simulation.venue.open_orders().count()
    );
    assert_eq!(simulation.engine.unresolved().unwrap(), []);
    let ids: BTreeSet<_> = simulation.venue.sent().iter().collect();
    assert_eq!(ids.len(), simulation.venue.sent().len(), "sent twice");
    let deployment = simulation.engine.deployment(id).unwrap();
    deployment.verify(simulation.engine.store()).unwrap();

    // No key has two answers, and none is left without one.
    let log = simulation.engine.store().log(id, 0).unwrap();
    let mut wanted = BTreeSet::new();
    let mut answered = Vec::new();
    for entry in &log {
        if let EventPayload::IntentResult(result) = &entry.event.payload {
            answered.push(result.key.clone());
        }
        if let Some(crate::Outcome::Evaluated(intents)) = &entry.outcome {
            wanted.extend(intents.iter().filter_map(|intent| intent.key().cloned()));
        }
    }
    assert_eq!(answered.len(), wanted.len(), "{answered:?}");
    assert_eq!(answered.into_iter().collect::<BTreeSet<_>>(), wanted);
}

#[test]
fn dca_buys_as_often_and_as_much_as_its_parameters_say() {
    let mut simulation = start_dca(Store::in_memory().unwrap(), dca_envelope());
    let steps = run(&mut simulation, "dca", &rising());

    let orders: Vec<_> = simulation
        .venue
        .arrived()
        .iter()
        .map(|(_, order)| {
            let keeper_events::OrderKind::Limit(limit) = &order.kind else {
                panic!("a trigger order");
            };
            (
                order.key.to_string(),
                order.size.to_string(),
                limit.price.to_string(),
            )
        })
        .collect();
    // 25 USDC at the worst price, which is 0.5% above the close.
    let order = |minute: u64, size: &str, price: &str| {
        (
            format!("buy-{}", START + minute * MINUTE),
            size.to_owned(),
            price.to_owned(),
        )
    };
    assert_eq!(
        orders,
        [
            order(0, "0.00028", "87937"),
            order(1, "0.00028", "87937"),
            order(2, "0.00028", "88038"),
            order(3, "0.00028", "88138"),
        ]
    );
    for (_, order) in simulation.venue.arrived() {
        let keeper_events::OrderKind::Limit(limit) = &order.kind else {
            unreachable!()
        };
        let most = order.size * limit.price;
        assert!(most <= number("25") && most > number("24"), "{most}");
    }

    // Bought at the closes: 87500 twice, 87600 and 87700.
    let ledger = simulation.engine.ledger("dca").unwrap();
    let holding = &ledger.markets()["BTC"].holding;
    assert_eq!(holding.size, number("0.00112"));
    assert_eq!(holding.cost, number("98.084"));
    assert_eq!(ledger.traded, number("98.084"));
    assert_eq!(ledger.fills, 4);
    // 0.045% of each, to the sixth decimal: 0.011025 twice, 0.011038, 0.011050.
    assert_eq!(ledger.fees, number("0.044138"));
    assert_eq!(rejections(&simulation, "dca"), []);
    assert_consistent(&simulation, "dca");

    let state = simulation.engine.deployment("dca").unwrap().state();
    let state = String::from_utf8(state.to_vec()).unwrap();
    assert!(state.contains(r#""spent":"100""#), "{state}");
    assert!(state.contains(r#""finished":true"#), "{state}");
    assert!(!steps.is_empty());

    // Everything it placed can be recognized.
    let tag = simulation.engine.tag("dca").unwrap();
    for (cloid, order) in simulation.venue.arrived() {
        assert_eq!(Tag::of(*cloid), Some(tag));
        assert_eq!(*cloid, tag.cloid("dca", order.key.as_str(), 0));
        assert_eq!(
            simulation.engine.owner(*cloid).unwrap(),
            Some(("dca".into(), order.key.clone()))
        );
    }
}

#[test]
fn two_simulations_are_the_same() {
    let logs = [(); 2].map(|()| {
        let mut simulation = start_dca(Store::in_memory().unwrap(), dca_envelope());
        run(&mut simulation, "dca", &rising());
        simulation.engine.store().log("dca", 0).unwrap()
    });
    assert!(logs[0] == logs[1]);
}

/// Everything a killed program leaves behind: its files, as they are right now.
fn copy_files(from: &Path, to: &Path) {
    for file in std::fs::read_dir(from).unwrap() {
        let file = file.unwrap();
        std::fs::copy(file.path(), to.join(file.file_name())).unwrap();
    }
}

/// Where a killed program leaves its data.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Disk {
    /// Real files, copied while the program still has them open.
    Files,
    /// The same database without the files, for tests that kill a lot.
    Memory,
}

/// Runs DCA, lets the program die once, and goes on with what it stored. `None` if
/// it did not die.
fn run_with_a_crash(disk: Disk, prepare: impl FnOnce(&mut Simulation)) -> Option<Simulation> {
    let (before, after) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let store = match disk {
        Disk::Files => Store::open(&before.path().join("keeper.db")).unwrap(),
        Disk::Memory => Store::in_memory().unwrap(),
    };
    let mut simulation = start_dca(store, dca_envelope());
    prepare(&mut simulation);

    let inputs = rising();
    let died = inputs
        .iter()
        .position(|input| simulation.input("dca", input.clone()).is_err())?;
    let Simulation {
        engine, venue, now, ..
    } = simulation;
    let store = match disk {
        Disk::Files => {
            copy_files(before.path(), after.path());
            Store::open(&after.path().join("keeper.db")).unwrap()
        }
        Disk::Memory => engine.into_store(),
    };

    let mut engine = Engine::open(store).unwrap();
    assert_eq!(
        engine.not_loaded().unwrap(),
        [("dca".into(), dca_envelope())]
    );
    engine.load("dca", DCA.clone()).unwrap();
    let mut simulation = Simulation::new(engine, venue, now);
    run(&mut simulation, "dca", &inputs[died..]);
    Some(simulation)
}

fn orders(simulation: &Simulation) -> &[(keeper_hyperliquid::Cloid, PlaceOrder)] {
    simulation.venue.arrived()
}

/// The two moments that matter most, for every request of the run: the leverage
/// and the four purchases.
#[test]
fn a_kill_around_a_request_neither_repeats_nor_loses_it() {
    let mut undisturbed = start_dca(Store::in_memory().unwrap(), dca_envelope());
    run(&mut undisturbed, "dca", &rising());
    let expected = orders(&undisturbed);

    for request in 0..5 {
        // The exchange has it and nobody knows: found by its id, not sent again.
        let simulation = run_with_a_crash(Disk::Files, |simulation| {
            simulation.kill = Some((request, Moment::BeforeTheAnswer))
        })
        .unwrap();
        assert_eq!(orders(&simulation), expected, "{request}");
        assert_eq!(rejections(&simulation, "dca"), [], "{request}");
        assert_consistent(&simulation, "dca");

        // The ledger says that it may have been sent, but it was not. The strategy
        // is told, and spends the money on a later purchase instead.
        let simulation = run_with_a_crash(Disk::Files, |simulation| {
            simulation.kill = Some((request, Moment::BeforeSending))
        })
        .unwrap();
        let [(_, code)] = rejections(&simulation, "dca").try_into().unwrap();
        assert_eq!(code, "never-arrived", "{request}");
        assert_eq!(orders(&simulation).len(), 4, "{request}");
        assert_eq!(simulation.engine.ledger("dca").unwrap().fills, 4);
        assert_consistent(&simulation, "dca");
    }
}

/// Kills the program after every single commit. This includes the moment in which
/// the ledger has a write that was certainly not sent: that one goes out after
/// the restart.
#[test]
fn a_kill_after_any_commit_neither_repeats_nor_loses_an_order() {
    let mut undisturbed = start_dca(Store::in_memory().unwrap(), dca_envelope());
    run(&mut undisturbed, "dca", &rising());

    let mut commits = 0;
    let mut uncertain = 0;
    while let Some(simulation) = run_with_a_crash(Disk::Memory, |simulation| {
        simulation.engine.store_for_tests().commits_left = Some(commits + 1);
    }) {
        commits += 1;
        assert_consistent(&simulation, "dca");
        assert_eq!(simulation.engine.ledger("dca").unwrap().fills, 4);
        let rejections = rejections(&simulation, "dca");
        if rejections.is_empty() {
            assert_eq!(orders(&simulation), orders(&undisturbed), "{commits}");
        } else {
            assert_eq!(rejections.len(), 1, "{commits}");
            assert_eq!(rejections[0].1, "never-arrived", "{commits}");
            uncertain += 1;
        }
    }
    assert!(commits > 60, "{commits}");
    assert_eq!(uncertain, 5, "one for each request");
}

#[test]
fn a_lost_request_or_answer_does_not_lead_to_a_second_order() {
    for request in 0..5 {
        for fault in [Fault::RequestLost, Fault::AnswerLost] {
            let mut simulation = start_dca(Store::in_memory().unwrap(), dca_envelope());
            let before = std::iter::repeat_n(None, request);
            simulation.venue.inject(before.chain([Some(fault)]));
            run(&mut simulation, "dca", &rising());

            assert_consistent(&simulation, "dca");
            assert_eq!(orders(&simulation).len(), 4, "{request} {fault:?}");
            assert_eq!(simulation.engine.ledger("dca").unwrap().fills, 4);
            let lost = usize::from(fault == Fault::RequestLost);
            assert_eq!(rejections(&simulation, "dca").len(), lost);
        }
    }
}

#[test]
fn dca_cannot_spend_more_than_the_envelope_allows() {
    let envelope = Envelope {
        allocated_usdc: number("60"),
        ..dca_envelope()
    };
    let mut simulation = start_dca(Store::in_memory().unwrap(), envelope);
    run(&mut simulation, "dca", &rising());
    // Two purchases fit, the third would not.
    assert_eq!(orders(&simulation).len(), 2);
    let rejections = rejections(&simulation, "dca");
    assert!(!rejections.is_empty());
    assert!(
        rejections
            .iter()
            .all(|(_, code)| code == "allocation-exceeded")
    );
    assert_consistent(&simulation, "dca");
}

// ---- The puppet ----

static PUPPET: LazyLock<Vec<u8>> = LazyLock::new(|| {
    keeper_strategy_build::component(Source::Example {
        package: "keeper-strategy-sdk",
        name: "puppet",
    })
    .unwrap()
});

/// A strategy that follows `examples/puppet.rs`, with its parameters.
fn puppet(script: &str) -> (Arc<Strategy>, String) {
    puppet_with_recovery(script, true)
}

fn puppet_with_recovery(script: &str, resume: bool) -> (Arc<Strategy>, String) {
    let manifest = json!({
        "manifest_version": 1,
        "id": "puppet",
        "version": "0.1.0",
        "publisher": "test",
        "title": "Puppet",
        "description": "Follows a script.",
        "interface": "sigla:strategy@0.2.0",
        "markets": [{
            "market": { "param": "market" },
            "channels": [
                { "type": "candle", "interval": "1m" },
                { "type": "quote", "min_interval_ms": 100 }
            ]
        }],
        "intents": ["place-order", "modify-order", "cancel-order", "set-leverage", "set-timer"],
        "params": [
            { "name": "market", "type": "market", "title": "Market" },
            {
                "name": "script",
                "type": "choice",
                "title": "Script",
                "options": [{ "value": script, "title": "The only one" }]
            }
        ],
        "backtest": { "fidelity": "none" },
        "builder_fee": { "tier": "standard" },
        "resume_after_position_change": resume
    });
    let params = json!({ "market": "BTC", "script": script }).to_string();
    (compile(&manifest.to_string(), PUPPET.clone()), params)
}

struct Stage {
    simulation: Simulation,
    strategy: Arc<Strategy>,
    minute: u64,
}

impl Stage {
    fn new(script: &str) -> Self {
        Self::with(script, |_| {})
    }

    fn with(script: &str, change: impl FnOnce(&mut Envelope)) -> Self {
        Self::with_store(script, Store::in_memory().unwrap(), change)
    }

    fn with_store(script: &str, store: Store, change: impl FnOnce(&mut Envelope)) -> Self {
        let (strategy, params) = puppet(script);
        let mut envelope = envelope(&strategy, &params);
        change(&mut envelope);
        let mut engine = Engine::open(store).unwrap();
        engine
            .start(
                Origin::Phone,
                "test",
                START,
                strategy.clone(),
                envelope,
                &params,
                markets(),
                vec![],
            )
            .unwrap();
        let venue = SimulatedVenue::new(markets(), Fees::default());
        let mut simulation = Simulation::new(engine, venue, START);
        simulation.exchange().unwrap();
        Self {
            simulation,
            strategy,
            minute: 0,
        }
    }

    fn engine(&mut self) -> &mut Engine {
        &mut self.simulation.engine
    }

    fn now(&self) -> Timestamp {
        self.simulation.now
    }

    /// The next candle, with a price that does not move.
    fn flat(&mut self, price: &str) {
        self.candle(price, price, price);
    }

    fn candle(&mut self, low: &str, high: &str, close: &str) {
        let input = at_close(candle(self.minute, low, high, close));
        self.simulation.input("test", input).unwrap();
        self.minute += 1;
    }

    /// What the strategy has heard, in order.
    fn heard(&self) -> Vec<String> {
        #[derive(Deserialize)]
        struct State {
            heard: Vec<String>,
        }
        let state = self.engine_ref().deployment("test").unwrap().state();
        serde_json::from_slice::<State>(state).unwrap().heard
    }

    const fn engine_ref(&self) -> &Engine {
        &self.simulation.engine
    }

    fn book(&self) -> Vec<String> {
        let orders = self.simulation.venue.open_orders();
        orders.map(|order| order.key.to_string()).collect()
    }

    fn pause_reasons(&self) -> Vec<PauseReason> {
        let pause = self.engine_ref().ledger("test").unwrap().pause();
        pause.map_or_else(Vec::new, |pause| {
            pause.causes.iter().map(|cause| cause.reason).collect()
        })
    }

    fn positions(&self) -> Vec<Position> {
        let size = self.simulation.venue.position("BTC");
        if size.is_zero() {
            return vec![];
        }
        vec![Position {
            market: "BTC".into(),
            size,
            entry_price: number("90000"),
        }]
    }

    fn resume(&mut self) -> Result<(), Error> {
        let (now, positions) = (self.now(), self.positions());
        self.engine()
            .resume("test", now, markets(), positions, false)?;
        self.simulation.exchange().unwrap();
        Ok(())
    }

    fn pause(&mut self) {
        let now = self.now();
        let durability = self
            .engine()
            .pause("test", now, PauseReason::Requested, "")
            .unwrap();
        assert_eq!(durability, Durability::Stored);
    }

    /// Ends the program and starts it again, with the same files.
    fn restart(self) -> Self {
        let Self {
            simulation,
            strategy,
            minute,
        } = self;
        let Simulation {
            engine, venue, now, ..
        } = simulation;
        let mut engine = Engine::open(engine.into_store()).unwrap();
        engine.load("test", strategy.clone()).unwrap();
        Self {
            simulation: Simulation::new(engine, venue, now),
            strategy,
            minute,
        }
    }
}

fn refused(result: Result<(), Error>) -> Refusal {
    match result {
        Err(Error::NotAllowed(refusal)) => refusal,
        other => panic!("{other:?}"),
    }
}

const HOLD: &str = "start leverage l 1
candle-1 place hold buy 0.001 91000 ioc
";

#[test]
fn a_waiting_child_takes_a_slot_until_the_parent_is_canceled() {
    let script = "start leverage l 1
        candle-1 place entry buy 0.001 88000 gtc stop guard 80000
        candle-2 place extra buy 0.001 87000 gtc
        candle-3 cancel withdraw entry
        candle-4 place later buy 0.001 87000 gtc";
    let mut one = Stage::with(script, |e| e.max_open_orders = 1);
    one.flat("90000");
    assert!(one.simulation.venue.arrived().is_empty());
    assert_eq!(
        rejections(&one.simulation, "test"),
        [("entry".into(), "too-many-open-orders".into())]
    );

    let mut two = Stage::with(script, |e| e.max_open_orders = 2);
    two.flat("90000");
    assert_eq!(two.book(), ["entry", "guard"]);
    let child = two
        .engine_ref()
        .tag("test")
        .unwrap()
        .cloid("test", "guard", 1);
    let mut two = two.restart();
    assert_eq!(
        two.engine_ref().owner(child).unwrap(),
        Some(("test".into(), "guard".parse().unwrap()))
    );
    two.flat("90000");
    assert_eq!(
        rejections(&two.simulation, "test"),
        [("extra".into(), "too-many-open-orders".into())]
    );
    two.flat("90000");
    assert!(two.book().is_empty());
    two.flat("90000");
    assert_eq!(two.book(), ["later"]);
    assert_consistent(&two.simulation, "test");
}

#[test]
fn a_stop_reaches_the_strategy_only_after_the_parent_result() {
    let script = "start leverage l 1
        candle-1 place entry buy 0.001 91000 ioc stop guard 80000
        candle-2 position-stop exit 79000";
    let runs = [(); 2].map(|()| {
        let mut stage = Stage::new(script);
        stage.simulation.venue.inject([Some(Fault::AnswerLost)]);
        stage.flat("90000");
        assert_eq!(stage.book(), ["guard"]);
        assert_eq!(
            stage.heard(),
            [
                "start",
                "l-accepted",
                "candle-1",
                "entry-accepted",
                "entry-filled",
                "entry-fill",
                "guard-open",
            ]
        );
        let mut stage = stage.restart();
        stage.flat("90000");
        assert_eq!(stage.book(), ["guard", "exit"]);
        stage.candle("78000", "90000", "88000");
        assert_eq!(stage.simulation.venue.position("BTC"), Decimal::ZERO);
        assert!(stage.book().is_empty());
        assert!(stage.heard().ends_with(&[
            "guard-triggered".into(),
            "guard-filled".into(),
            "guard-fill".into(),
            "exit-reduceOnlyCanceled".into(),
            "candle-3".into(),
        ]));
        let engine = stage.engine_ref();
        let child = engine.tag("test").unwrap().cloid("test", "guard", 1);
        assert_eq!(
            engine.owner(child).unwrap(),
            Some(("test".into(), "guard".parse().unwrap()))
        );
        assert_consistent(&stage.simulation, "test");
        let log = engine.store().log("test", 0).unwrap();
        let events: Vec<_> = log
            .iter()
            .map(|entry| (entry.event.time, &entry.event.payload))
            .collect();
        (
            serde_json::to_string(&events).unwrap(),
            format!("{log:?}"),
            engine.deployment("test").unwrap().state().to_vec(),
        )
    });
    assert_eq!(runs[0], runs[1]);
}

#[test]
fn an_ioc_child_occupies_the_only_slot_even_after_a_partial_fill() {
    let mut stage = Stage::with(
        "start leverage l 1
        candle-1 place entry buy 0.002 91000 ioc stop guard 80000
        candle-2 place extra buy 0.001 85000 gtc",
        |e| e.max_open_orders = 1,
    );
    stage.simulation.venue.limit_next_fill_to(number("0.001"));
    stage.flat("90000");
    let ledger = stage.engine_ref().ledger("test").unwrap();
    let stop = ledger.open_orders().next().unwrap();
    assert_eq!(stop.terms.size, number("0.002"));
    assert!(!stop.waiting_for_parent());
    stage.flat("90000");
    assert_eq!(
        rejections(&stage.simulation, "test"),
        [("extra".into(), "too-many-open-orders".into())]
    );
    stage.flat("80000");
    assert!(stage.book().is_empty());
    assert_consistent(&stage.simulation, "test");
}

#[test]
fn a_child_key_is_reserved_even_after_a_restart_and_a_final_fill() {
    let mut stage = Stage::new(
        "start leverage l 1
        candle-1 place entry buy 0.001 91000 ioc stop guard 80000
        candle-1 place guard buy 0.001 88000 gtc
        candle-1 place duplicate buy 0.001 88000 gtc stop guard 79000
        candle-3 place guard buy 0.001 91000 ioc
        candle-3 place another buy 0.001 91000 ioc stop entry 79000",
    );
    stage.flat("90000");
    assert_eq!(stage.book(), ["guard"]);
    stage.flat("80000");
    let mut stage = stage.restart();
    stage.flat("90000");
    assert_eq!(stage.simulation.venue.arrived().len(), 1);
    assert!(stage.book().is_empty());
    assert_eq!(stage.simulation.venue.position("BTC"), Decimal::ZERO);
    assert_eq!(
        stage
            .heard()
            .iter()
            .filter(|name| name.ends_with("-accepted"))
            .count(),
        2
    );
}

#[test]
fn a_stop_uses_the_mark_and_ignores_earlier_extremes() {
    let mut stage = Stage::new(
        "start leverage l 1
        candle-1 place entry buy 0.001 88000 gtc stop guard 80000",
    );
    stage.flat("90000");
    stage.candle("75000", "90000", "85000");
    assert_eq!(stage.book(), ["guard"]);
    let now = stage.now() + 1;
    stage
        .simulation
        .input(
            "test",
            Input::Event {
                time: now,
                payload: EventPayload::Quote(keeper_events::Quote {
                    market: "BTC".into(),
                    mark_price: number("80000"),
                    mid_price: Some(number("85000")),
                    oracle_price: None,
                }),
            },
        )
        .unwrap();
    assert!(stage.book().is_empty());
    assert_eq!(stage.simulation.venue.position("BTC"), Decimal::ZERO);
    assert_consistent(&stage.simulation, "test");
}

#[test]
fn late_open_reports_cannot_reopen_a_canceled_parent_or_its_stop() {
    use keeper_events::{Fill, Liquidity, OrderStatus, OrderUpdate, Side};

    let mut stage = Stage::new(
        "start leverage l 1
        candle-1 place entry buy 0.001 88000 gtc stop guard 80000",
    );
    let sent = stage.now() + MINUTE;
    stage
        .engine()
        .handle(
            "test",
            sent,
            EventPayload::CandleClosed(candle(0, "90000", "90000", "90000")),
        )
        .unwrap();
    let request = stage.engine().next_request(sent).unwrap().unwrap();
    let mut stage = stage.restart();
    let now = sent + MINUTE;
    let engine = stage.engine();
    engine.bind_order(now, request.id, 1000).unwrap();
    engine
        .bind_order(now, request.attached_cloid.unwrap(), 1001)
        .unwrap();
    engine.observe_open(now, 1000, number("0.0006")).unwrap();

    let update = |order: &str, status, detail: &str, time| {
        EventPayload::OrderUpdate(OrderUpdate {
            order: order.parse().unwrap(),
            market: "BTC".into(),
            status,
            remaining_size: number("0.001"),
            detail: detail.into(),
            time,
        })
    };
    for key in ["entry", "guard"] {
        let canceled = update(key, OrderStatus::Canceled, "canceled", sent + 2);
        engine.handle("test", now, canceled).unwrap();
    }
    let entry = "entry".parse().unwrap();
    engine
        .confirm_remainders("test", now, std::slice::from_ref(&entry))
        .unwrap();
    // The stop is gone. The parent is over but still owes a fill.
    for key in ["entry", "guard"] {
        let open = update(key, OrderStatus::Open, "open", sent);
        engine.handle("test", now, open).unwrap();
    }
    let fill = EventPayload::Fill(Fill {
        order: entry,
        market: "BTC".into(),
        side: Side::Buy,
        price: number("88000"),
        size: number("0.0004"),
        fee: Decimal::ZERO,
        fee_token: "USDC".into(),
        closed_pnl: Decimal::ZERO,
        liquidity: Liquidity::Maker,
        trade_id: 1,
        time: sent + 1,
    });
    engine.handle("test", now, fill).unwrap();
    assert_eq!(
        stage.heard(),
        [
            "start",
            "l-accepted",
            "candle-1",
            "entry-accepted",
            "entry-canceled",
            "guard-canceled",
            "entry-fill",
        ]
    );
}

#[test]
fn a_rejected_child_is_evidence_for_one_accepted_parent() {
    let mut stage = Stage::new(
        "start leverage l 1
        candle-1 place entry buy 0.001 88000 gtc stop guard 80000",
    );
    let now = stage.now() + MINUTE;
    stage
        .engine()
        .handle(
            "test",
            now,
            EventPayload::CandleClosed(candle(0, "90000", "90000", "90000")),
        )
        .unwrap();
    let request = stage.engine().next_request(now).unwrap().unwrap();
    let mut stage = stage.restart();
    assert_eq!(
        stage.engine_ref().unresolved().unwrap(),
        std::slice::from_ref(&request)
    );
    let report = EventPayload::OrderUpdate(keeper_events::OrderUpdate {
        order: "guard".parse().unwrap(),
        market: "BTC".into(),
        status: keeper_events::OrderStatus::Rejected,
        remaining_size: number("0.001"),
        detail: "minTradeNtlRejected".into(),
        time: now,
    });
    for _ in 0..2 {
        stage.engine().handle("test", now, report.clone()).unwrap();
    }
    stage
        .engine()
        .answered(now, request.id, Answer::Accepted)
        .unwrap();
    assert!(
        stage
            .heard()
            .ends_with(&["entry-accepted".into(), "guard-minTradeNtlRejected".into()])
    );
    let ledger = stage.engine_ref().ledger("test").unwrap();
    assert_eq!(
        ledger
            .open_orders()
            .map(|order| order.terms.key.as_str())
            .collect::<Vec<_>>(),
        ["entry"]
    );
    assert!(stage.engine_ref().unresolved().unwrap().is_empty());
}

#[test]
fn a_strategy_sees_the_starting_mark_before_the_first_candle() {
    let (strategy, params) = puppet("start view-mark");
    let mut engine = Engine::open(Store::in_memory().unwrap()).unwrap();
    let mut markets = markets();
    markets[0].mark_price = Some(number("87654.32"));
    engine
        .start(
            Origin::Phone,
            "test",
            START,
            strategy.clone(),
            envelope(&strategy, &params),
            &params,
            markets,
            vec![],
        )
        .unwrap();
    let deployment = engine.deployment("test").unwrap();
    assert_eq!(deployment.view(), Some(r#"{"mark":"87654.32"}"#));
    assert_eq!(
        engine.ledger("test").unwrap().markets()["BTC"].price,
        Some(number("87654.32"))
    );
}

#[test]
fn bad_views_do_not_change_writes_or_the_last_valid_view() {
    let view = r#"{ "rounds": 1 }"#;
    let large = format!(r#"{{"value":"{}"}}"#, "x".repeat(16 * 1024));
    let mut stage = Stage::new(&format!(
        "{HOLD}
        start view {view}
        candle-1 view {{broken
        candle-2 view {large}
        candle-2 place next buy 0.001 80000 gtc"
    ));
    stage.flat("90000");
    stage.flat("90000");
    assert_eq!(stage.book(), ["next"]);
    assert_eq!(stage.simulation.venue.position("BTC"), number("0.001"));
    assert!(stage.pause_reasons().is_empty());
    let stage = stage.restart();
    let deployment = stage.engine_ref().deployment("test").unwrap();
    assert_eq!(deployment.view(), Some(view));
    deployment.verify(stage.engine_ref().store()).unwrap();
}

#[test]
fn the_strategy_can_end_and_release_its_market() {
    let mut stage = Stage::new(
        "start timer next 1
start end
candle-1 fail
next-fired fail",
    );
    stage.flat("90000");
    let stage = stage.restart();
    let deployment = stage.engine_ref().deployment("test").unwrap();
    assert_eq!(deployment.status(), Status::Ended);
    assert_eq!(stage.heard(), ["start"]);
    assert!(!stage.engine_ref().may_open("test"));
    deployment.verify(stage.engine_ref().store()).unwrap();
    let mut stage = stage;
    start_unknown(&mut stage).unwrap();
}

#[test]
fn the_end_time_survives_a_restart() {
    let mut stage = Stage::new("candle-1 end");
    stage.flat("90000");
    let ended = stage.simulation.now();
    let stage = stage.restart();
    let ledger = stage.engine_ref().ledger("test").unwrap();
    assert!(ended > ledger.deployed_at());
    assert_eq!(ledger.standing_since(), ended);
}

#[test]
fn the_strategy_can_pause_and_keep_its_protection() {
    let mut stage = Stage::new(&format!(
        "{HOLD}
        candle-2 place opening buy 0.001 80000 gtc
        candle-2 place protection sell 0.001 99000 gtc reduce-only
        candle-3 pause shortfall
        candle-3 place more buy 0.001 91000 ioc"
    ));
    stage.flat("90000");
    stage.flat("90000");
    stage.flat("90000");
    assert_eq!(stage.book(), ["protection"]);
    assert_eq!(stage.simulation.venue.position("BTC"), number("0.001"));
    let stage = stage.restart();
    let engine = stage.engine_ref();
    assert_eq!(engine.deployment("test").unwrap().status(), Status::Paused);
    let pause = engine.ledger("test").unwrap().pause().unwrap();
    assert_eq!(pause.causes[0].message, "shortfall");
    assert_eq!(pause.causes[0].reason, PauseReason::StrategyRequested);
    assert!(!engine.may_open("test"));
}

// ---- The kill switch ----

/// The release leads to no trade. The deployment has to be resumed as well.
#[test]
fn a_deployment_stays_paused_after_the_kill_switch_is_released() {
    let mut stage = Stage::new(&format!(
        "{HOLD}
        candle-2 place resting buy 0.001 80000 gtc
        candle-2 place protection sell 0.001 99000 gtc reduce-only
        stop place late buy 0.001 91000 ioc
        stop place way-out sell 0.0004 89000 ioc reduce-only
        resume leverage again 1
        candle-3 place more buy 0.001 91000 ioc"
    ));
    stage.flat("90000");
    stage.flat("90000");
    let now = stage.now();
    let engaged = stage.engine().engage_kill_switch(now);
    assert_eq!(engaged, Durability::Stored);
    stage.simulation.exchange().unwrap();
    // What reduces risk goes through, also when the strategy hears that it is paused.
    let expected = [("late".to_owned(), "kill-switch".to_owned())];
    assert_eq!(rejections(&stage.simulation, "test"), expected);
    let size = stage.simulation.venue.position("BTC");
    assert_eq!(size, number("0.0006"));
    assert_eq!(stage.book(), ["protection"]);
    assert_eq!(refused(stage.resume()), Refusal::KillSwitchEngaged);

    let now = stage.now();
    stage.engine().release_kill_switch(now).unwrap();
    for _ in 0..3 {
        stage.flat("90000");
    }
    assert_eq!(stage.pause_reasons(), [PauseReason::KillSwitch]);
    assert!(!stage.engine().may_open("test"));
    assert_eq!(stage.simulation.venue.position("BTC"), size);
    let mut stage = stage.restart();
    assert_eq!(stage.pause_reasons(), [PauseReason::KillSwitch]);

    stage.resume().unwrap();
    // That it was resumed is still so after another restart.
    let mut stage = stage.restart();
    assert_eq!(stage.pause_reasons(), []);
    stage.flat("90000");
    assert_eq!(stage.simulation.venue.position("BTC"), number("0.0016"));
    assert_consistent(&stage.simulation, "test");
}

/// Every deployment, and each of them goes on by itself.
#[test]
fn the_kill_switch_pauses_every_deployment() {
    let mut engine = Engine::open(Store::in_memory().unwrap()).unwrap();
    let info = |market: &str| MarketInfo {
        market: market.into(),
        ..markets().remove(0)
    };
    let start = |engine: &mut Engine, market: &str| {
        let (strategy, params) = puppet("");
        let params = params.replace("BTC", market);
        let envelope = Envelope {
            markets: vec![market.into()],
            ..envelope(&strategy, &params)
        };
        let origin = Origin::Phone;
        let markets = vec![info(market)];
        engine
            .start(
                origin,
                market,
                START,
                strategy,
                envelope,
                &params,
                markets,
                vec![],
            )
            .unwrap();
    };
    start(&mut engine, "BTC");
    start(&mut engine, "ETH");
    let _ = engine.engage_kill_switch(START);
    engine.release_kill_switch(START).unwrap();
    assert!(!engine.may_open("BTC") && !engine.may_open("ETH"));
    let resumed = engine.resume("ETH", START, vec![info("ETH")], vec![], false);
    resumed.unwrap();
    assert!(!engine.may_open("BTC") && engine.may_open("ETH"));
    // One that is new was not there when it was engaged.
    start(&mut engine, "SOL");
    assert!(engine.may_open("SOL"));
}

/// Whichever comes first, the kill switch neither hides a reason nor lifts what follows
/// from it.
#[test]
fn the_kill_switch_keeps_the_other_reasons() {
    use PauseReason::{DrawdownLimit, KillSwitch, PositionMismatch, Requested};
    let pause = |stage: &mut Stage, reason| {
        let now = stage.now();
        let _ = stage.engine().pause("test", now, reason, "").unwrap();
    };
    for is_first in [true, false] {
        for reason in [Requested, PositionMismatch] {
            let mut stage = Stage::new("");
            let now = stage.now();
            if is_first {
                pause(&mut stage, reason);
            }
            let _ = stage.engine().engage_kill_switch(now);
            if !is_first {
                pause(&mut stage, reason);
            }
            stage.engine().release_kill_switch(now).unwrap();
            let mut stage = stage.restart();
            let mut expected = [reason, KillSwitch];
            if !is_first {
                expected.reverse();
            }
            assert_eq!(stage.pause_reasons(), expected);
            if reason == PositionMismatch {
                assert_eq!(refused(stage.resume()), Refusal::PositionMismatch);
                let accepted = stage.engine().resume("test", now, markets(), vec![], true);
                accepted.unwrap();
            } else {
                stage.resume().unwrap();
            }
            assert_eq!(stage.pause_reasons(), []);
        }
    }

    let mut stage = Stage::with(HOLD, |envelope| {
        envelope.max_drawdown_percent = number("1");
    });
    stage.flat("90000");
    stage.flat("70000");
    assert_eq!(stage.pause_reasons(), [DrawdownLimit]);
    let now = stage.now();
    let _ = stage.engine().engage_kill_switch(now);
    stage.engine().release_kill_switch(now).unwrap();
    let mut stage = stage.restart();
    assert_eq!(stage.pause_reasons(), [DrawdownLimit, KillSwitch]);
    assert_eq!(refused(stage.resume()), Refusal::DrawdownLimit);
}

/// The way of the command line while nothing runs: it does not load the deployments.
/// Even the release may happen before anybody does.
#[test]
fn a_kill_switch_engaged_without_the_deployment_pauses_it() {
    for is_released_first in [true, false] {
        let stage = Stage::new("");
        let Stage {
            simulation,
            strategy,
            ..
        } = stage;
        let mut engine = Engine::open(simulation.engine.into_store()).unwrap();
        assert_eq!(engine.engage_kill_switch(START), Durability::Stored);
        if is_released_first {
            engine.release_kill_switch(START).unwrap();
        }
        let mut engine = Engine::open(engine.into_store()).unwrap();
        engine.load("test", strategy.clone()).unwrap();
        if !is_released_first {
            engine.release_kill_switch(START).unwrap();
        }
        assert!(!engine.may_open("test"));
        let pause = engine.ledger("test").unwrap().pause().unwrap().clone();
        assert_eq!(pause.causes[0].reason, PauseReason::KillSwitch);
        // A phone may have signed for this one already.
        let mut engine = Engine::open(engine.into_store()).unwrap();
        engine.load("test", strategy.clone()).unwrap();
        assert_eq!(engine.ledger("test").unwrap().pause(), Some(&pause));

        engine.poll(START).unwrap();
        let resumed = engine.resume("test", START, markets(), vec![], false);
        resumed.unwrap();
        let mut engine = Engine::open(engine.into_store()).unwrap();
        engine.load("test", strategy).unwrap();
        assert!(engine.may_open("test"));
    }
}

/// The disk fails, or the program ends, at any moment of it. Unless the switch itself is
/// lost with the program, which its answer says, the deployment is paused afterwards.
#[test]
fn a_kill_switch_that_is_not_stored_in_full_still_pauses() {
    let script = format!("{HOLD}candle-2 place low buy 0.001 80000 gtc");
    let paused = [PauseReason::KillSwitch];
    let mut moments = 0;
    for commits in 1.. {
        let mut stage = Stage::new(&script);
        stage.flat("90000");
        stage.flat("90000");
        stage.engine().store_for_tests().commits_left = Some(commits);
        let now = stage.now();
        let _ = stage.engine().engage_kill_switch(now);
        let is_over = stage.engine().store_for_tests().commits_left.is_some();
        stage.engine().store_for_tests().commits_left = None;
        // The program ends here.
        let mut stage = stage.restart();
        assert_eq!(stage.pause_reasons(), paused, "{commits}");
        stage.engine().release_kill_switch(now).unwrap();
        stage.flat("90000");
        assert_eq!(stage.book(), [""; 0]);
        let mut stage = stage.restart();
        assert_eq!(stage.pause_reasons(), paused, "{commits}");
        stage.resume().unwrap();
        assert_eq!(stage.restart().pause_reasons(), [], "{commits}");
        if is_over {
            break;
        }
        moments += 1;
    }
    assert!(moments > 1, "{moments}");

    // Nothing is stored, and the program goes on.
    let mut stage = Stage::new(&script);
    stage.flat("90000");
    stage.engine().store_for_tests().disk_full = true;
    let now = stage.now();
    let engaged = stage.engine().engage_kill_switch(now);
    assert_eq!(engaged, Durability::InMemoryOnly);
    assert_eq!(stage.pause_reasons(), paused);
    stage.engine().store_for_tests().disk_full = false;
    stage.engine().release_kill_switch(now).unwrap();
    assert!(!stage.engine().may_open("test"));
    let mut stage = stage.restart();
    assert_eq!(stage.pause_reasons(), paused);
    stage.flat("90000");
    assert_eq!(stage.simulation.venue.arrived().len(), 1);
}

/// A second engagement is another pause, and the same command again is not.
#[test]
fn engaging_the_kill_switch_again_names_another_pause() {
    let mut stage = Stage::new("");
    let pause = |stage: &Stage| {
        let ledger = stage.engine_ref().ledger("test").unwrap();
        ledger.pause().unwrap().clone()
    };
    let engage = |id: u8| Command {
        id: [id; 16],
        what: Tightening::EngageKillSwitch,
    };
    assert_eq!(stage.engine().obey(START, &engage(1)).unwrap(), STORED);
    let first = pause(&stage);
    let repeated = stage.engine().obey(START, &engage(1)).unwrap();
    assert_eq!(repeated, Verdict::Repeated(Ok(())));
    assert_eq!(pause(&stage), first);
    assert_eq!(stage.engine().obey(START, &engage(2)).unwrap(), STORED);
    let second = pause(&stage);
    assert_ne!(second.id, first.id);
    assert_eq!(second.causes, first.causes);
    // The release changes nothing about it.
    stage.engine().release_kill_switch(START).unwrap();
    assert_eq!(pause(&stage), second);
}

/// A reset stops everything, but nobody has engaged the kill switch.
#[test]
fn a_halt_leaves_no_pause_behind() {
    let mut stage = Stage::new("");
    stage.engine().halt();
    assert!(!stage.engine().may_open("test"));
    assert_eq!(stage.pause_reasons(), []);
    let mut stage = stage.restart();
    assert_eq!(stage.pause_reasons(), []);
    assert!(stage.engine().may_open("test"));
}

/// The switch does what a pause does to the orders.
#[test]
fn the_kill_switch_withdraws_opening_orders_and_keeps_the_rest() {
    let mut stage = Stage::new(&format!(
        "{HOLD}
        candle-2 place low buy 0.001 80000 gtc
        candle-2 place lower buy 0.001 70000 gtc
        candle-2 place protection sell 0.001 99000 gtc reduce-only"
    ));
    stage.flat("90000");
    stage.flat("90000");
    assert_eq!(stage.book(), ["protection", "low", "lower"]);

    // The first cancellation is lost.
    stage.simulation.venue.inject([Some(Fault::RequestLost)]);
    let now = stage.now();
    let engaged = stage.engine().engage_kill_switch(now);
    assert_eq!(engaged, Durability::Stored);
    // No other event is needed.
    stage.simulation.exchange().unwrap();
    assert_eq!(stage.book(), ["protection"]);
    assert_eq!(stage.simulation.venue.position("BTC"), number("0.001"));
    assert_eq!(stage.pause_reasons(), [PauseReason::KillSwitch]);
    assert_consistent(&stage.simulation, "test");
}

/// The request was on its way when the switch was engaged.
#[test]
fn an_order_that_gets_through_at_the_last_moment_is_withdrawn() {
    let mut stage = Stage::new("start leverage l 1\ncandle-1 place low buy 0.001 80000 gtc");
    let payload = EventPayload::CandleClosed(candle(0, "90000", "90000", "90000"));
    let now = START + MINUTE;
    stage.engine().handle("test", now, payload).unwrap();
    let request = stage.engine().next_request(now).unwrap().unwrap();
    let _ = stage.engine().engage_kill_switch(now);
    let answer = stage.simulation.venue.send(&request, now);
    assert_eq!(stage.book(), ["low"]);
    stage.engine().answered(now, request.id, answer).unwrap();
    stage.simulation.exchange().unwrap();
    assert_eq!(stage.book(), [""; 0]);
    assert_consistent(&stage.simulation, "test");
}

#[test]
fn dca_does_not_buy_while_the_kill_switch_is_engaged() {
    let mut simulation = start_dca(Store::in_memory().unwrap(), dca_envelope());
    let inputs = rising();
    run(&mut simulation, "dca", &inputs[..2]);
    let bought = orders(&simulation).len();
    let _ = simulation.engine.engage_kill_switch(1);
    run(&mut simulation, "dca", &inputs[2..4]);
    assert_eq!(orders(&simulation).len(), bought);

    simulation.engine.release_kill_switch(2).unwrap();
    run(&mut simulation, "dca", &inputs[4..6]);
    assert_eq!(orders(&simulation).len(), bought, "not without the user");
    let (now, size) = (simulation.now(), simulation.venue.position("BTC"));
    let position = Position {
        market: "BTC".into(),
        size,
        entry_price: number("87500"),
    };
    let positions = vec![position];
    let resumed = simulation
        .engine
        .resume("dca", now, markets(), positions, false);
    resumed.unwrap();
    run(&mut simulation, "dca", &inputs[6..]);
    assert_eq!(orders(&simulation).len(), 4, "the money was still there");
}

/// What was allowed a moment ago is not sent once the switch is engaged.
#[test]
fn the_kill_switch_stops_what_was_not_sent_yet() {
    let mut stage = Stage::new("start leverage l 1\ncandle-1 place buy buy 0.001 91000 ioc");
    let payload = EventPayload::CandleClosed(candle(0, "90000", "90000", "90000"));
    let now = START + MINUTE;
    stage.engine().handle("test", now, payload).unwrap();
    let _ = stage.engine().engage_kill_switch(now);
    assert_eq!(stage.engine().next_request(now).unwrap(), None);
    assert_eq!(stage.heard().last().unwrap(), "buy-rejected:kill-switch");
}

#[test]
fn the_kill_switch_survives_a_restart_and_blocks_starts() {
    let mut stage = Stage::new("");
    stage.pause();
    let _ = stage.engine().engage_kill_switch(5);
    let first = stage.engine().kill_switch().unwrap();
    let mut stage = stage.restart();
    assert_eq!(stage.engine().kill_switch(), Some(first));

    assert_eq!(refused(stage.resume()), Refusal::KillSwitchEngaged);
    let (strategy, params) = puppet("");
    let envelope = envelope(&strategy, &params);
    let started = stage.engine().start(
        Origin::Phone,
        "new",
        START,
        strategy,
        envelope,
        &params,
        markets(),
        vec![],
    );
    assert_eq!(refused(started.map(drop)), Refusal::KillSwitchEngaged);

    let _ = stage.engine().engage_kill_switch(6);
    let second = stage.engine().kill_switch().unwrap();
    assert_ne!(first.engagement, second.engagement);
    stage.engine().release_kill_switch(7).unwrap();
    assert_eq!(
        refused(stage.engine().release_kill_switch(8)),
        Refusal::WrongState
    );
    assert_eq!(
        stage.engine().kill_switch().unwrap().engagement,
        second.engagement
    );
    // Releasing it does not resume anybody.
    let reasons = [PauseReason::Requested, PauseReason::KillSwitch];
    assert_eq!(stage.pause_reasons(), reasons);
}

/// Stopping has to work even if the disk does not.
#[test]
fn a_stop_that_cannot_be_stored_is_in_force() {
    let script = format!("{HOLD}candle-2 place more buy 0.001 91000 ioc");
    // Either nothing was written, or it was and nobody knows.
    let breaks: [fn(&mut Store); 2] = [
        |store| store.disk_full = true,
        |store| store.commits_left = Some(1),
    ];
    for break_disk in breaks {
        let mut stage = Stage::new(&script);
        stage.flat("90000");
        break_disk(stage.engine().store_for_tests());
        let durability = stage
            .engine()
            .pause("test", START, PauseReason::Requested, "");
        assert_eq!(durability.unwrap(), Durability::InMemoryOnly);
        assert_eq!(stage.pause_reasons(), [PauseReason::Requested]);
        stage.engine().store_for_tests().disk_full = false;
        // The disk works again, and the pause gets there without being asked for
        // once more.
        stage.flat("90000");
        assert_eq!(stage.simulation.venue.arrived().len(), 1);
        let mut stage = stage.restart();
        assert_eq!(stage.pause_reasons(), [PauseReason::Requested]);
        stage.resume().unwrap();

        let mut stage = Stage::new(&script);
        stage.flat("90000");
        break_disk(stage.engine().store_for_tests());
        assert_eq!(
            stage.engine().engage_kill_switch(1),
            Durability::InMemoryOnly
        );
        stage.engine().store_for_tests().disk_full = false;
        stage.flat("90000");
        assert_eq!(stage.simulation.venue.arrived().len(), 1);
    }
}

// ---- Commands ----

fn pause_command(id: u8, deployment: &str) -> Command {
    Command {
        id: [id; 16],
        what: Tightening::Pause(deployment.into()),
    }
}

const STORED: Verdict = Verdict::Accepted(Durability::Stored);

#[test]
fn a_command_is_carried_out_once() {
    let mut stage = Stage::new("");
    let engage = Command {
        id: [1; 16],
        what: Tightening::EngageKillSwitch,
    };
    let pause = pause_command(2, "test");
    assert_eq!(stage.engine().obey(1, &engage).unwrap(), STORED);
    assert_eq!(stage.engine().obey(START, &pause).unwrap(), STORED);
    let reasons = [PauseReason::KillSwitch, PauseReason::Requested];
    assert_eq!(stage.pause_reasons(), reasons);

    // Somebody has undone both when the repeats arrive.
    stage.engine().release_kill_switch(2).unwrap();
    stage.resume().unwrap();
    let mut stage = stage.restart();
    for command in [&engage, &pause, &pause_command(1, "test")] {
        let verdict = stage.engine().obey(START, command).unwrap();
        assert_eq!(verdict, Verdict::Repeated(Ok(())));
    }
    assert!(!stage.engine().is_kill_switch_engaged());
    assert_eq!(stage.pause_reasons(), []);

    // Another tap is another command.
    let again = pause_command(3, "test");
    assert_eq!(stage.engine().obey(START, &again).unwrap(), STORED);
    assert_eq!(stage.pause_reasons(), [PauseReason::Requested]);
}

/// The same bytes are to be sent again then, and have to work.
#[test]
fn a_command_that_cannot_be_stored_is_in_force_and_leaves_no_trace() {
    const NOT_STORED: Verdict = Verdict::Accepted(Durability::InMemoryOnly);
    let mut stage = Stage::new("");
    let commands = [
        Command {
            id: [1; 16],
            what: Tightening::EngageKillSwitch,
        },
        pause_command(2, "test"),
        pause_command(3, "unknown"),
    ];
    stage.engine().store_for_tests().disk_full = true;
    for command in &commands {
        assert_eq!(stage.engine().obey(START, command).unwrap(), NOT_STORED);
    }
    assert!(stage.engine().is_kill_switch_engaged());
    assert!(!stage.engine().may_open("test"));
    let reasons = [PauseReason::KillSwitch, PauseReason::Requested];
    assert_eq!(stage.pause_reasons(), reasons);

    stage.engine().store_for_tests().disk_full = false;
    stage.engine().release_kill_switch(START).unwrap();
    assert_eq!(refused(start_unknown(&mut stage)), Refusal::Superseded);
    for command in &commands {
        assert_eq!(stage.engine().obey(START, command).unwrap(), STORED);
        let again = stage.engine().obey(START, command).unwrap();
        assert_eq!(again, Verdict::Repeated(Ok(())));
    }
}

fn start_unknown(stage: &mut Stage) -> Result<(), Error> {
    let (strategy, params) = puppet("");
    let envelope = envelope(&strategy, &params);
    let started = stage.engine().start(
        Origin::Phone,
        "unknown",
        START,
        strategy,
        envelope,
        &params,
        markets(),
        vec![],
    );
    started.map(drop)
}

#[test]
fn a_pause_that_overtakes_the_start_prevents_it_for_good() {
    let mut stage = Stage::new("");
    let pause = pause_command(1, "unknown");
    assert_eq!(stage.engine().obey(START, &pause).unwrap(), STORED);
    let mut stage = stage.restart();
    // Not `MarketInUse`, which would pass.
    assert_eq!(refused(start_unknown(&mut stage)), Refusal::Superseded);
}

/// The command line is judged where the deployment is written, so that a phone
/// that is paired at the same time cannot be overtaken.
#[test]
fn the_command_line_starts_nothing_once_a_phone_is_paired() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("keeper.db");
    let mut engine = Engine::open(Store::open(&path).unwrap()).unwrap();
    let (strategy, params) = puppet("");
    let mut start = |by, id: &str| {
        let envelope = envelope(&strategy, &params);
        let (strategy, markets) = (strategy.clone(), markets());
        let started = engine.start(by, id, START, strategy, envelope, &params, markets, vec![]);
        started.map(drop)
    };
    // Written by the part that talks to phones, after the engine was opened.
    let mut other = Store::open(&path).unwrap();
    let phone = crate::Phone {
        channel_key: [1; 65],
        command_key: [2; 65],
        claims_sha256: [3; 32],
        receipt: vec![],
    };
    assert!(other.pair(1, &phone, 1).unwrap());
    let refusal = Refusal::CommandLineNotTrusted;
    assert_eq!(refused(start(Origin::CommandLine, "one")), refusal);
    // Also without the phone.
    assert!(other.remove_device(2, &[1; 65]).unwrap());
    assert_eq!(refused(start(Origin::CommandLine, "two")), refusal);
    start(Origin::Phone, "three").unwrap();
}

/// Before anybody can send a request, a power cut can no longer undo that it is
/// being sent.
#[test]
fn a_request_is_synced_before_it_is_handed_out() {
    let mut stage = Stage::new("start leverage l 1\ncandle-1 place buy buy 0.001 91000 ioc");
    let payload = EventPayload::CandleClosed(candle(0, "90000", "90000", "90000"));
    let now = START + MINUTE;
    stage.engine().handle("test", now, payload).unwrap();
    assert!(stage.engine().next_request(now + 1).unwrap().is_some());
    assert_eq!(stage.engine().store_for_tests().synced, Some(now + 1));
}

// ---- Commands that a phone has signed ----

const PHONE: crate::DeviceKey = [1; 65];

fn paired(path: &Path) -> Engine {
    let mut store = Store::open(path).unwrap();
    let phone = crate::Phone {
        channel_key: PHONE,
        command_key: [2; 65],
        claims_sha256: [3; 32],
        receipt: vec![],
    };
    store.pair(1, &phone, 1).unwrap();
    let mut engine = Engine::open(store).unwrap();
    engine.install(DCA.clone());
    for (id, _) in engine.not_loaded().unwrap() {
        engine.load(&id, DCA.clone()).unwrap();
    }
    engine
}

fn approved(id: u8, engine: &Engine, what: Loosening) -> Approved {
    Approved {
        id: [id; 16],
        device: PHONE,
        issued_at: START,
        expires_at: START + MINUTE,
        engagement: engine.kill_switch().map(|state| state.engagement),
        what,
    }
}

#[test]
fn both_end_commands_release_dca_without_signalling_an_intent_to_the_strategy() {
    for close in [false, true] {
        let files = tempfile::tempdir().unwrap();
        let mut engine = paired(&files.path().join("store"));
        let start = approved(1, &engine, signed_start());
        assert_eq!(
            engine.loosen(START, &start, circumstances()).unwrap().0,
            STORED
        );
        let mut sim = Simulation::new(
            engine,
            SimulatedVenue::new(markets(), Fees::default()),
            START,
        );
        sim.input("dca", flat(0, "87500")).unwrap();
        let now = sim.now();
        let before = sim.venue.position("BTC");
        assert_eq!(before, number("0.00028"));
        let command = if close {
            let close = approved(
                2,
                &sim.engine,
                Loosening::Close {
                    deployment: "dca".into(),
                    envelope: dca_envelope(),
                },
            );
            sim.engine
                .loosen(now, &close, Circumstances::default())
                .unwrap()
                .0
        } else {
            sim.engine
                .obey(
                    now,
                    &Command {
                        id: [2; 16],
                        what: Tightening::End("dca".into()),
                    },
                )
                .unwrap()
        };
        assert!(matches!(
            command,
            Verdict::End {
                repeated: false,
                ..
            }
        ));
        sim.exchange().unwrap();
        let deployment = sim.engine.deployment("dca").unwrap();
        assert_eq!(deployment.status(), Status::Ended);
        let receipt = sim.engine.ledger("dca").unwrap().end_receipt().unwrap();
        assert_eq!(receipt.remaining.as_deref(), Some(&[][..]));
        assert_eq!(receipt.error, None);
        assert_eq!(
            sim.venue.position("BTC"),
            if close { Decimal::ZERO } else { before }
        );
        let orders = sim.venue.arrived();
        assert_eq!(orders.len(), 1 + usize::from(close));
        if close {
            let order = &orders[1].1;
            assert_eq!(order.size, before);
            assert_eq!(order.side, keeper_events::Side::Sell);
            assert!(order.reduce_only);
            assert!(matches!(&order.kind, keeper_events::OrderKind::Limit(limit)
                if limit.time_in_force == keeper_events::TimeInForce::Ioc));
        }
        deployment.verify(sim.engine.store()).unwrap();
        let resume = sim.engine.resume("dca", now, markets(), vec![], false);
        assert!(matches!(
            resume,
            Err(Error::NotAllowed(Refusal::WrongState))
        ));
        sim.engine
            .start(
                Origin::Phone,
                "new",
                now,
                DCA.clone(),
                dca_envelope(),
                DCA_PARAMS,
                markets(),
                vec![],
            )
            .unwrap();
    }
}

fn signed_close(stage: &Stage, id: u8) -> Approved {
    let engine = stage.engine_ref();
    approved(
        id,
        engine,
        Loosening::Close {
            deployment: "test".into(),
            envelope: engine.envelope("test").unwrap().clone(),
        },
    )
}

fn end_stage(script: &str) -> Stage {
    let mut stage = Stage::new(script);
    pair_phone(&mut stage);
    stage.flat("90000");
    stage.flat("90000");
    stage
}

fn pair_phone(stage: &mut Stage) {
    let phone = crate::Phone {
        channel_key: PHONE,
        command_key: [2; 65],
        claims_sha256: [3; 32],
        receipt: vec![],
    };
    stage.engine().store_for_tests().pair(1, &phone, 1).unwrap();
}

#[test]
fn ending_blocks_queued_strategy_orders_even_if_reduce_only() {
    let mut stage = end_stage(&format!(
        "{HOLD}
        candle-3 place late sell 0.001 89000 ioc reduce-only"
    ));
    let Input::Event { time, payload } = flat(2, "90000") else {
        unreachable!()
    };
    stage.engine().handle("test", time, payload).unwrap();
    let command = Command {
        id: [1; 16],
        what: Tightening::End("test".into()),
    };
    stage.engine().obey(time, &command).unwrap();
    assert!(stage.engine().next_request(time).unwrap().is_none());
    assert_eq!(stage.simulation.venue.position("BTC"), number("0.001"));
}

#[test]
fn a_removed_phone_cannot_close_a_position() {
    let mut stage = end_stage(HOLD);
    let close = signed_close(&stage, 1);
    let now = stage.now();
    assert_eq!(stage.engine().examine(now, &close).unwrap(), None);
    stage
        .engine()
        .store_for_tests()
        .remove_device(now, &PHONE)
        .unwrap();
    let verdict = stage
        .engine()
        .loosen(now, &close, Circumstances::default())
        .unwrap()
        .0;
    assert_eq!(verdict, Verdict::Refused(Refusal::PhoneNotPinned));
    assert!(
        stage
            .engine_ref()
            .ledger("test")
            .unwrap()
            .end_receipt()
            .is_none()
    );
    assert_eq!(stage.simulation.venue.position("BTC"), number("0.001"));
}

const PROTECTED: &str = "start leverage l 1
    candle-1 place entry buy 0.001 91000 ioc stop guard 80000
    candle-2 place opening buy 0.001 70000 gtc
    candle-2 place profit sell 0.001 99000 gtc reduce-only";

#[test]
fn ending_keeps_only_the_stop_in_the_receipt_and_at_the_venue() {
    let mut stage = end_stage(PROTECTED);
    assert_eq!(stage.book().len(), 3);
    let now = stage.now();
    let command = Command {
        id: [1; 16],
        what: Tightening::End("test".into()),
    };
    stage.engine().obey(now, &command).unwrap();
    stage.simulation.exchange().unwrap();
    let mut stage = stage.restart();
    assert_eq!(stage.book(), ["guard"]);
    assert_eq!(stage.simulation.venue.position("BTC"), number("0.001"));
    let Verdict::End {
        receipt,
        repeated: true,
    } = stage.engine().obey(now, &command).unwrap()
    else {
        panic!("lost the receipt")
    };
    let orders = receipt.remaining.unwrap();
    let mut actual = stage.simulation.venue.open_orders();
    assert_eq!(orders.len(), 1);
    assert_eq!(&orders[0].terms, actual.next().unwrap());
    let cloid = stage
        .engine_ref()
        .tag("test")
        .unwrap()
        .cloid("test", "guard", 1);
    assert_eq!(orders[0].cloid, cloid);
    assert_eq!(
        stage.engine_ref().deployment("test").unwrap().status(),
        Status::Ended
    );
}

#[test]
fn a_partial_close_keeps_the_stop_until_a_fresh_command_flattens() {
    let mut stage = end_stage(PROTECTED);
    let close = signed_close(&stage, 1);
    let now = stage.now();
    stage.simulation.venue.limit_next_fill_to(number("0.0004"));
    stage
        .engine()
        .loosen(now, &close, Circumstances::default())
        .unwrap();
    stage.simulation.exchange().unwrap();
    let mut stage = stage.restart();
    let end = stage
        .engine_ref()
        .ledger("test")
        .unwrap()
        .end_receipt()
        .unwrap()
        .clone();
    assert_eq!(end.error.as_deref(), Some("position-remains"));
    assert_eq!(
        stage.engine_ref().deployment("test").unwrap().status(),
        Status::Paused
    );
    assert_eq!(stage.book(), ["guard"]);
    assert_eq!(stage.simulation.venue.position("BTC"), number("0.0006"));
    assert_eq!(stage.simulation.venue.arrived().len(), 4);
    let retry = signed_close(&stage, 2);
    stage
        .engine()
        .loosen(now, &retry, Circumstances::default())
        .unwrap();
    stage.simulation.exchange().unwrap();
    assert_eq!(stage.book(), Vec::<String>::new());
    assert_eq!(stage.simulation.venue.position("BTC"), Decimal::ZERO);
    assert_eq!(
        stage.engine_ref().deployment("test").unwrap().status(),
        Status::Ended
    );
    let orders = stage.simulation.venue.arrived();
    assert_eq!(orders.len(), 5);
    assert_ne!(orders[3].0, orders[4].0);
    assert_eq!(orders[4].1.size, number("0.0006"));
    let repeat = stage
        .engine()
        .loosen(now, &close, Circumstances::default())
        .unwrap()
        .0;
    assert_eq!(
        repeat,
        Verdict::End {
            receipt: end,
            repeated: true
        }
    );
}

#[test]
fn closing_after_an_upgrade_uses_the_deployments_price_tick() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("keeper.db");
    let script = "start leverage l 1
        candle-1 place hold buy 0.02 1000 ioc";
    let mut stage = Stage::with_store(script, Store::open(&path).unwrap(), |_| {});
    pair_phone(&mut stage);
    stage.flat("998.5");
    assert_eq!(stage.simulation.venue.position("BTC"), number("0.02"));

    // Before the engine could close a position, the precision lived only in Start.
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE ledgers SET ledger = json_remove(ledger, '$.markets.BTC.size_decimals')",
            [],
        )
        .unwrap();
    let mut stage = stage.restart();
    let close = signed_close(&stage, 1);
    let now = stage.now();
    stage
        .engine()
        .loosen(now, &close, Circumstances::default())
        .unwrap();
    stage.simulation.exchange().unwrap();
    let order = &stage.simulation.venue.arrived().last().unwrap().1;
    let keeper_events::OrderKind::Limit(limit) = &order.kind else {
        unreachable!()
    };
    assert_eq!(limit.price, number("948.5"));
    assert_eq!(stage.simulation.venue.position("BTC"), Decimal::ZERO);
}

#[test]
fn ending_survives_a_crash_after_cancellation_or_the_close_order() {
    for sent in [2, 3] {
        let mut stage = end_stage(PROTECTED);
        let now = stage.now();
        let close = signed_close(&stage, 1);
        stage
            .engine()
            .loosen(now, &close, Circumstances::default())
            .unwrap();
        stage.simulation.kill = Some((sent - 1, Moment::BeforeTheAnswer));
        assert!(stage.simulation.exchange().is_err());
        let mut stage = stage.restart();
        stage.simulation.run_until(now).unwrap();
        assert_eq!(
            stage.engine_ref().deployment("test").unwrap().status(),
            Status::Ended
        );
        assert_eq!(stage.simulation.venue.position("BTC"), Decimal::ZERO);
        assert!(stage.book().is_empty());
        assert_eq!(stage.simulation.venue.arrived().len(), 4);
        let sent = stage.simulation.venue.sent();
        assert_eq!(sent.len(), sent.iter().collect::<BTreeSet<_>>().len());
    }
}

#[test]
fn a_strategy_close_uses_the_same_settlement_and_ignores_a_broken_stop_handler() {
    let mut stage = end_stage(&format!(
        "{HOLD}
        candle-2 end-close
        stop fail"
    ));
    assert_eq!(
        stage.engine_ref().deployment("test").unwrap().status(),
        Status::Ended
    );
    assert_eq!(stage.simulation.venue.position("BTC"), Decimal::ZERO);
    assert_eq!(stage.simulation.venue.arrived().len(), 2);
    let receipt = stage
        .engine_ref()
        .ledger("test")
        .unwrap()
        .end_receipt()
        .unwrap();
    assert_eq!(receipt.command, None);
    assert!(receipt.close && receipt.error.is_none());
    stage.simulation.exchange().unwrap();
    assert_eq!(stage.simulation.venue.arrived().len(), 2);
}

#[test]
fn a_cancel_ack_is_not_a_close_and_a_late_fill_counts() {
    let mut stage = end_stage(&format!(
        "{HOLD}
        candle-2 place opening buy 0.001 70000 gtc"
    ));
    let now = stage.now();
    let close = signed_close(&stage, 1);
    stage
        .engine()
        .loosen(now, &close, Circumstances::default())
        .unwrap();
    stage.engine().poll(now).unwrap();
    let cancel = stage.engine().next_request(now).unwrap().unwrap();
    assert!(matches!(cancel.write, Write::Cancel { .. }));
    stage
        .engine()
        .answered(now, cancel.id, Answer::Accepted)
        .unwrap();
    assert!(stage.engine().end_checks().unwrap().is_empty());
    assert!(stage.engine().next_request(now).unwrap().is_none());
    let key = "opening".parse().unwrap();
    let update = keeper_events::OrderUpdate {
        order: key,
        market: "BTC".into(),
        status: keeper_events::OrderStatus::Canceled,
        remaining_size: number("0.0005"),
        detail: "canceled".into(),
        time: now,
    };
    stage
        .engine()
        .handle("test", now, EventPayload::OrderUpdate(update))
        .unwrap();
    assert!(stage.engine().end_checks().unwrap().is_empty());
    let fill = keeper_events::Fill {
        order: "opening".parse().unwrap(),
        market: "BTC".into(),
        side: keeper_events::Side::Buy,
        size: number("0.0005"),
        price: number("70000"),
        fee_token: "USDC".into(),
        fee: Decimal::ZERO,
        closed_pnl: Decimal::ZERO,
        liquidity: keeper_events::Liquidity::Maker,
        trade_id: 999,
        time: now,
    };
    stage
        .engine()
        .handle("test", now, EventPayload::Fill(fill))
        .unwrap();
    let check = stage.engine().end_checks().unwrap().pop().unwrap();
    let stale = [("BTC".to_owned(), number("0.001"))].into();
    stage
        .engine()
        .confirm_end(now, &check, &stale, &Default::default())
        .unwrap();
    assert!(stage.engine().next_request(now).unwrap().is_none());
    let actual = [("BTC".to_owned(), number("0.0015"))].into();
    stage
        .engine()
        .confirm_end(now, &check, &actual, &Default::default())
        .unwrap();
    let request = stage.engine().next_request(now).unwrap().unwrap();
    let Write::Place(close) = request.write else {
        unreachable!()
    };
    assert_eq!(close.size, number("0.0015"));
}

#[test]
fn a_fresh_close_needs_two_matching_reads_after_a_position_mismatch() {
    let mut stage = end_stage(HOLD);
    let now = stage.now();
    let read = |stage: &mut Stage, size: &str| {
        let check = stage.engine().end_checks().unwrap().pop().unwrap();
        let positions = [("BTC".to_owned(), number(size))].into();
        stage
            .engine()
            .confirm_end(now, &check, &positions, &Default::default())
            .unwrap();
        check
    };
    let _ = stage
        .engine()
        .pause("test", now, PauseReason::PositionMismatch, "changed")
        .unwrap();
    for id in [1, 2] {
        let close = signed_close(&stage, id);
        stage
            .engine()
            .loosen(now, &close, Circumstances::default())
            .unwrap();
        stage.engine().poll(now).unwrap();
        read(&mut stage, "0.002");
        assert!(stage.engine().next_request(now).unwrap().is_none());
        if id == 1 {
            let ledger = stage.engine_ref().ledger("test").unwrap();
            assert_eq!(
                ledger.end_receipt().unwrap().error.as_deref(),
                Some("position-mismatch")
            );
        }
    }
    read(&mut stage, "0.003");
    assert!(stage.engine().next_request(now).unwrap().is_none());
    stage = stage.restart();
    stage.engine().poll(now).unwrap();
    let check = read(&mut stage, "0.003");
    // Replaying the same read cannot confirm the new size.
    let changed = [("BTC".to_owned(), number("0.003"))].into();
    stage
        .engine()
        .confirm_end(now, &check, &changed, &Default::default())
        .unwrap();
    assert!(stage.engine().next_request(now).unwrap().is_none());
    read(&mut stage, "0.003");
    let request = stage.engine().next_request(now).unwrap().unwrap();
    let Write::Place(order) = request.write else {
        panic!("expected a close")
    };
    assert_eq!(order.size, number("0.003"));
    assert_eq!(order.side, keeper_events::Side::Sell);
    assert!(order.reduce_only);
    assert!(stage.engine().next_request(now).unwrap().is_none());
}

#[test]
fn a_close_that_never_arrived_is_not_sent_again() {
    let mut stage = end_stage(HOLD);
    let close = signed_close(&stage, 1);
    let now = stage.now();
    stage.simulation.venue.inject([Some(Fault::RequestLost)]);
    stage
        .engine()
        .loosen(now, &close, Circumstances::default())
        .unwrap();
    stage.simulation.exchange().unwrap();
    let mut stage = stage.restart();
    stage.simulation.run_until(now).unwrap();
    let receipt = stage
        .engine_ref()
        .ledger("test")
        .unwrap()
        .end_receipt()
        .unwrap();
    assert_eq!(receipt.error.as_deref(), Some("position-remains"));
    assert_eq!(stage.simulation.venue.position("BTC"), number("0.001"));
    assert_eq!(stage.simulation.venue.arrived().len(), 1);
}

fn signed_start() -> Loosening {
    Loosening::Start {
        deployment: "dca".into(),
        envelope: dca_envelope(),
        params: DCA_PARAMS.into(),
    }
}

fn signed_resumption(engine: &Engine) -> Loosening {
    Loosening::Resume {
        deployment: "dca".into(),
        envelope: dca_envelope(),
        pause: engine.ledger("dca").unwrap().pause().unwrap().id,
        accept_changed_positions: false,
    }
}

fn circumstances() -> Circumstances {
    Circumstances {
        markets: markets(),
        ..Circumstances::default()
    }
}

#[test]
fn a_phone_cannot_override_the_manifest_after_a_position_change() {
    let files = tempfile::tempdir().unwrap();
    let mut engine = paired(&files.path().join("store"));
    let (strategy, params) = puppet_with_recovery("start pause ready", false);
    let envelope = envelope(&strategy, &params);
    engine.install(strategy);
    let start = Loosening::Start {
        deployment: "test".into(),
        envelope: envelope.clone(),
        params,
    };
    let command = approved(1, &engine, start);
    assert_eq!(
        engine.loosen(START, &command, circumstances()).unwrap().0,
        Verdict::Accepted(Durability::Stored)
    );
    assert_eq!(
        engine
            .pause("test", START, PauseReason::PositionMismatch, "changed")
            .unwrap(),
        Durability::Stored
    );
    let pause = engine.ledger("test").unwrap().pause().unwrap().id;
    let resume = Loosening::Resume {
        deployment: "test".into(),
        envelope,
        pause,
        accept_changed_positions: true,
    };
    let command = approved(2, &engine, resume);
    assert_eq!(
        engine.loosen(START, &command, circumstances()).unwrap().0,
        Verdict::Refused(Refusal::PositionMismatch)
    );
    assert_eq!(engine.deployment("test").unwrap().status(), Status::Paused);
}

/// The program ends after every single write in turn, with the write done, or the disk
/// gives up before it. A command is known if and only if it is in force, and giving it
/// again puts it into force once.
#[test]
fn a_signed_command_and_its_id_are_stored_together() {
    type Prepare = fn(&mut Engine) -> Loosening;
    type InForce = fn(&Engine) -> bool;
    let cases: [(Prepare, InForce); 3] = [
        (
            |_| signed_start(),
            |engine| engine.store().record("dca").unwrap().is_some(),
        ),
        (
            |engine| {
                let start = approved(1, engine, signed_start());
                let started = engine.loosen(START, &start, circumstances());
                assert_eq!(started.unwrap().0, STORED);
                let pause = pause_command(2, "dca");
                assert_eq!(engine.obey(START, &pause).unwrap(), STORED);
                signed_resumption(engine)
            },
            |engine| engine.store().record("dca").unwrap().unwrap().status == Status::Running,
        ),
        (
            |engine| {
                let _ = engine.engage_kill_switch(START);
                Loosening::ReleaseKillSwitch
            },
            |engine| !engine.is_kill_switch_engaged(),
        ),
    ];
    for (prepare, is_in_force) in cases {
        for commits in 1.. {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("keeper.db");
            let mut engine = paired(&path);
            let what = prepare(&mut engine);
            let command = approved(9, &engine, what);
            assert!(!is_in_force(&engine));
            engine.store_for_tests().commits_left = Some(commits);
            let result = engine.loosen(START, &command, circumstances());
            let is_over = engine.store_for_tests().commits_left.is_some();
            // Whoever gave it is not told that it failed if it is in force.
            assert_eq!(result.is_ok(), is_in_force(&engine), "{commits}");
            drop(engine);

            let mut engine = paired(&path);
            let known = engine.store().command(&command.id).unwrap();
            assert_eq!(known.is_some(), is_in_force(&engine), "{commits}");
            let again = engine.loosen(START, &command, circumstances());
            let expected = known.map_or(STORED, Verdict::Repeated);
            assert_eq!(again.unwrap().0, expected, "{commits}");
            assert!(is_in_force(&engine));
            engine.poll(START).unwrap();
            if is_over {
                break;
            }
        }
        // Nothing gets to the disk at all.
        let directory = tempfile::tempdir().unwrap();
        let mut engine = paired(&directory.path().join("keeper.db"));
        let what = prepare(&mut engine);
        let command = approved(9, &engine, what);
        engine.store_for_tests().disk_full = true;
        engine.loosen(START, &command, circumstances()).unwrap_err();
        engine.store_for_tests().disk_full = false;
        assert!(!is_in_force(&engine));
        let again = engine.loosen(START, &command, circumstances());
        assert_eq!(again.unwrap().0, STORED);
    }
}

/// The part that talks to phones removes it after the signature was checked.
#[test]
fn a_phone_that_was_removed_loosens_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("keeper.db");
    let mut engine = paired(&path);
    let start = approved(1, &engine, signed_start());
    assert_eq!(engine.examine(START, &start).unwrap(), None);
    let mut other = Store::open(&path).unwrap();
    other.remove_device(START, &PHONE).unwrap();
    // A browser cannot sign.
    other.pin_device(START, &PHONE).unwrap();
    let refused = Verdict::Refused(Refusal::PhoneNotPinned);
    let result = engine.loosen(START, &start, circumstances());
    assert_eq!(result.unwrap().0, refused);
    assert_eq!(engine.not_loaded().unwrap(), []);
    assert_eq!(engine.deployments().count(), 0);

    let _ = engine.engage_kill_switch(START);
    let release = approved(2, &engine, Loosening::ReleaseKillSwitch);
    let result = engine.loosen(START, &release, Circumstances::default());
    assert_eq!(result.unwrap().0, refused);
    assert!(engine.is_kill_switch_engaged());
}

/// Between the look at the command and its end, Hyperliquid is asked. Whatever is
/// stopped meanwhile stays stopped.
#[test]
fn a_stop_overtakes_a_signed_command() {
    let directory = tempfile::tempdir().unwrap();
    let mut engine = paired(&directory.path().join("keeper.db"));
    let start = approved(1, &engine, signed_start());
    assert_eq!(engine.examine(START, &start).unwrap(), None);
    let pause = pause_command(2, "dca");
    assert_eq!(engine.obey(START, &pause).unwrap(), STORED);
    let result = engine.loosen(START, &start, circumstances());
    assert_eq!(result.unwrap().0, Verdict::Refused(Refusal::Superseded));

    let mut start = approved(3, &engine, signed_start());
    let Loosening::Start { deployment, .. } = &mut start.what else {
        unreachable!()
    };
    *deployment = "other".into();
    assert_eq!(engine.examine(START, &start).unwrap(), None);
    let _ = engine.engage_kill_switch(START);
    let result = engine.loosen(START, &start, circumstances());
    let refused = Verdict::Refused(Refusal::KillSwitchEngaged);
    assert_eq!(result.unwrap().0, refused);
    // The switch is released, but the start is from before it.
    let release = approved(4, &engine, Loosening::ReleaseKillSwitch);
    let result = engine.loosen(START, &release, Circumstances::default());
    assert_eq!(result.unwrap().0, STORED);
    start.id = [5; 16];
    let result = engine.loosen(START, &start, circumstances());
    assert_eq!(result.unwrap().0, Verdict::Refused(Refusal::Superseded));
}

// ---- Pauses ----

#[test]
fn a_pause_withdraws_opening_orders_and_keeps_the_rest() {
    let mut stage = Stage::new(&format!(
        "{HOLD}
        candle-2 place low buy 0.001 80000 gtc
        candle-2 place lower buy 0.001 70000 gtc
        candle-2 place protection sell 0.001 99000 gtc reduce-only
        stop place late buy 0.001 91000 ioc
        stop cancel mine lower"
    ));
    stage.flat("90000");
    stage.flat("90000");
    // What reduces risk is sent first.
    assert_eq!(stage.book(), ["protection", "low", "lower"]);

    // The strategy's own cancellation arrives, the first one of the engine is
    // lost.
    let faults = [None, Some(Fault::RequestLost)];
    stage.simulation.venue.inject(faults);
    stage.pause();
    stage.simulation.exchange().unwrap();
    assert_eq!(stage.book(), ["protection"]);
    assert_eq!(stage.simulation.venue.position("BTC"), number("0.001"));
    let heard = stage.heard();
    assert!(heard.contains(&"late-rejected:paused".into()), "{heard:?}");
    assert!(heard.contains(&"low-canceled".into()), "{heard:?}");
    assert_eq!(
        rejections(&stage.simulation, "test"),
        [("late".into(), "paused".into())]
    );
    assert_consistent(&stage.simulation, "test");

    // No market data while paused, and none is made up for.
    stage.flat("90000");
    assert!(!stage.heard().contains(&"candle-3".into()));

    let mut stage = stage.restart();
    assert_eq!(stage.pause_reasons(), [PauseReason::Requested]);
    assert_eq!(
        stage.engine().deployment("test").unwrap().status(),
        Status::Paused
    );
    stage.resume().unwrap();
    assert_eq!(stage.pause_reasons(), []);
    assert_eq!(stage.heard().last().unwrap(), "resume");
    assert_eq!(refused(stage.resume()), Refusal::WrongState);
}

#[test]
fn every_pause_has_its_own_name() {
    let mut stage = Stage::new("");
    let mut ids = Vec::new();
    for _ in 0..3 {
        stage.pause();
        ids.push(
            stage
                .engine_ref()
                .ledger("test")
                .unwrap()
                .pause()
                .unwrap()
                .id,
        );
    }
    assert!(ids[0] != ids[1] && ids[1] != ids[2] && ids[0] != ids[2]);
    assert_eq!(stage.pause_reasons(), [PauseReason::Requested]);
}

#[test]
fn a_strategy_that_fails_is_paused_and_hears_of_its_timer_later() {
    let mut stage = Stage::new(&format!(
        "{HOLD}
        candle-2 place resting buy 0.001 80000 gtc
        candle-2 timer wake 1000
        wake-fired fail"
    ));
    stage.flat("90000");
    stage.flat("90000");
    assert_eq!(stage.book(), ["resting"]);
    stage.flat("90000");
    assert_eq!(stage.pause_reasons(), [PauseReason::StrategyFailed]);
    let pause = stage.engine_ref().ledger("test").unwrap().pause().unwrap();
    assert!(pause.causes[0].message.contains("the script says so"));
    assert_eq!(stage.book(), [""; 0], "its opening orders are cancelled");
    assert_eq!(stage.simulation.venue.position("BTC"), number("0.001"));

    // Somebody asks for a pause as well. That does not hide the failure.
    stage.pause();
    assert_eq!(
        stage.pause_reasons(),
        [PauseReason::StrategyFailed, PauseReason::Requested]
    );

    let mut stage = stage.restart();
    stage.resume().unwrap();
    // Without this, a strategy that lives by its timer would never wake up again.
    let heard = stage.heard();
    assert_eq!(heard[heard.len() - 2..], ["resume", "wake-missed"]);
}

#[test]
fn a_strategy_that_never_gives_up_is_paused() {
    let mut stage = Stage::with(
        "candle-1 leverage l# 5\nrejected leverage l# 5",
        |envelope| envelope.max_leverage = 1,
    );
    stage.flat("90000");
    assert_eq!(stage.pause_reasons(), [PauseReason::StrategyFailed]);
    let events = stage.heard().len();
    assert!(events < 40, "{events}");
}

// ---- The drawdown limit ----

#[test]
fn a_deployment_that_lost_too_much_never_runs_again() {
    let new = || {
        Stage::with(
            "start leverage l 1
            candle-1 place hold buy 0.01 91000 ioc
            candle-3 place more buy 0.001 91000 ioc
            candle-3 place way-out sell 0.01 70000 ioc reduce-only",
            |envelope| envelope.max_drawdown_percent = number("10"),
        )
    };
    let mut stage = new();
    stage.flat("90000");
    // 1000 allocated and 0.405 of fees: the equity is 999.595, and then 1099.595.
    stage.flat("100000");
    assert_eq!(stage.pause_reasons(), []);
    // The limit is 10% below the highest equity, at 989.6355.
    stage.flat("89100");
    assert_eq!(stage.pause_reasons(), []);
    assert_eq!(stage.simulation.venue.position("BTC"), number("0.001"));
    assert_eq!(stage.engine_ref().ledger("test").unwrap().fills, 3);

    let mut stage = new();
    stage.flat("90000");
    stage.flat("100000");
    stage.flat("89000");
    assert_eq!(stage.pause_reasons(), [PauseReason::DrawdownLimit]);
    assert_eq!(
        rejections(&stage.simulation, "test"),
        [("more".into(), "drawdown-limit".into())]
    );
    assert_eq!(stage.simulation.venue.position("BTC"), Decimal::ZERO);
    let mut stage = stage.restart();
    assert_eq!(refused(stage.resume()), Refusal::DrawdownLimit);
}

/// The strategy gets no market data then, but the loss is real.
#[test]
fn the_drawdown_limit_counts_during_a_pause() {
    let mut stage = Stage::with(
        "start leverage l 1\ncandle-1 place hold buy 0.01 91000 ioc",
        |envelope| envelope.max_drawdown_percent = number("10"),
    );
    stage.flat("90000");
    stage.pause();
    let id = stage
        .engine_ref()
        .ledger("test")
        .unwrap()
        .pause()
        .unwrap()
        .id;
    stage.flat("79000");
    stage.flat("90000");
    assert_eq!(
        stage.pause_reasons(),
        [PauseReason::Requested, PauseReason::DrawdownLimit]
    );
    let pause = stage.engine_ref().ledger("test").unwrap().pause().unwrap();
    assert_ne!(pause.id, id, "a command to resume signed before is void");
    assert_eq!(refused(stage.resume()), Refusal::DrawdownLimit);

    // While it runs, it does not depend on the candles the strategy asked for.
    let mut stage = Stage::with(
        "start leverage l 1\ncandle-1 place hold buy 0.01 91000 ioc",
        |envelope| envelope.max_drawdown_percent = number("10"),
    );
    stage.flat("90000");
    let now = stage.now();
    let mut mark = |price: &str, time| {
        let price = number(price);
        stage.engine().mark_price(now, "BTC", price, time).unwrap();
        stage.pause_reasons()
    };
    assert_eq!(mark("70000", now - 1), [], "an old price told again");
    assert_eq!(mark("79000", now), [PauseReason::DrawdownLimit]);
    assert_eq!(
        stage.engine_ref().deployment("test").unwrap().status(),
        Status::Paused
    );
}

// ---- Positions that changed from outside ----

#[test]
fn a_changed_position_has_to_be_accepted() {
    let mut stage = Stage::new(HOLD);
    stage.flat("90000");
    stage.pause();
    let sold = |stage: &mut Stage, accept| {
        let now = stage.now();
        stage
            .engine()
            .resume("test", now, markets(), vec![], accept)
            .map(drop)
    };
    assert_eq!(refused(sold(&mut stage, false)), Refusal::PositionMismatch);
    let before = stage
        .engine_ref()
        .ledger("test")
        .unwrap()
        .equity(number("1000"));
    sold(&mut stage, true).unwrap();
    let ledger = stage.engine_ref().ledger("test").unwrap();
    assert_eq!(ledger.markets()["BTC"].holding.size, Decimal::ZERO);
    assert_eq!(ledger.equity(number("1000")), before);

    // Found by reconciliation, and since then undone by hand.
    let mut stage = Stage::new("");
    let now = stage.now();
    let _ = stage
        .engine()
        .pause("test", now, PauseReason::PositionMismatch, "")
        .unwrap();
    assert_eq!(refused(stage.resume()), Refusal::PositionMismatch);
}

// ---- What the strategy hears ----

/// Hyperliquid may report an order before the answer to its request is here, or
/// when that is lost.
#[test]
fn the_result_comes_before_everything_else_about_an_order() {
    let mut stage = Stage::new(HOLD);
    stage.simulation.venue.inject([Some(Fault::AnswerLost)]);
    stage.flat("90000");
    assert_eq!(
        stage.heard(),
        [
            "start",
            "l-accepted",
            "candle-1",
            "hold-accepted",
            "hold-filled",
            "hold-fill"
        ]
    );
    assert_consistent(&stage.simulation, "test");
}

#[test]
fn a_used_key_is_ignored() {
    let mut stage = Stage::new(
        "start leverage l 1
        candle-1 place buy buy 0.001 91000 ioc
        candle-1 place buy buy 0.002 91000 ioc
        candle-2 place buy buy 0.003 91000 ioc
        candle-2 leverage buy 2
        candle-3 place zero buy 0.001 80000 ioc
        candle-4 place zero buy 0.001 91000 ioc",
    );
    for _ in 0..4 {
        stage.flat("90000");
    }
    assert_eq!(stage.simulation.venue.position("BTC"), number("0.001"));
    assert_eq!(
        rejections(&stage.simulation, "test"),
        [("zero".into(), "ioc-cancel".into())],
        "also after a rejection"
    );
    assert_consistent(&stage.simulation, "test");
}

/// Turned down for good, because it never arrived, and then it is there.
#[test]
fn an_order_that_must_not_exist_pauses_the_deployment() {
    let mut stage = Stage::new("start leverage l 1\ncandle-1 place buy buy 0.001 80000 gtc");
    let payload = EventPayload::CandleClosed(candle(0, "90000", "90000", "90000"));
    let now = START + MINUTE;
    stage.engine().handle("test", now, payload).unwrap();
    let request = stage.engine().next_request(now).unwrap().unwrap();
    let engine = stage.engine();
    let open = |in_flight, unresolved| OpenWrites {
        in_flight,
        unresolved,
    };
    assert_eq!(engine.open_writes("test").unwrap(), open(1, 0));
    engine.answered(now, request.id, Answer::Unknown).unwrap();
    engine.answered(now, request.id, Answer::Unknown).unwrap();
    assert_eq!(engine.unresolved().unwrap(), std::slice::from_ref(&request));
    assert_eq!(engine.open_writes("test").unwrap(), open(0, 1));
    engine
        .answered(now, request.id, Answer::NeverArrived)
        .unwrap();

    stage.simulation.venue.send(&request, now);
    stage.simulation.exchange().unwrap();
    assert_eq!(stage.pause_reasons(), [PauseReason::PositionMismatch]);
    assert!(!stage.heard().contains(&"buy-open".into()));
    assert_eq!(stage.book(), [""; 0], "and it is cancelled");

    // History is told again after a restart. This is not news.
    let mut stage = stage.restart();
    let now = stage.now();
    stage
        .engine()
        .resume("test", now, markets(), vec![], true)
        .unwrap();
    stage.simulation.exchange().unwrap();
    assert_eq!(stage.pause_reasons(), []);
}

/// A rate limit, for example. The order would stay open otherwise.
#[test]
fn a_refused_withdrawal_is_tried_again() {
    let mut stage = Stage::new("start leverage l 1\ncandle-1 place buy buy 0.001 80000 gtc");
    stage.flat("90000");
    stage.pause();
    let now = stage.now();
    let request = stage.engine().next_request(now).unwrap().unwrap();
    assert!(matches!(request.write, Write::Cancel { .. }));
    let refusal = Answer::Rejected {
        code: "rate-limit".into(),
        message: String::new(),
    };
    stage.engine().answered(now, request.id, refusal).unwrap();
    assert_eq!(stage.engine().next_request(now).unwrap(), None);
    let later = now + 10_000;
    stage.engine().poll(later).unwrap();
    let again = stage.engine().next_request(later).unwrap().unwrap();
    assert_eq!(again.write, request.write);
    assert_ne!(again.id, request.id);
}

// ---- The exchange ----

#[test]
fn a_limit_order_fills_only_when_the_price_goes_through_it() {
    let mut stage = Stage::new(
        "start leverage l 1
        candle-1 place buy buy 0.001 89000 gtc
        candle-1 place sell sell 0.001 91000 gtc
        candle-4 modify lower sell - 90500
        candle-6 place now buy 0.001 90001 gtc
        candle-6 place refused buy 0.001 90001 alo
        candle-6 place touching buy 0.001 90000 ioc",
    );
    stage.flat("90000");
    assert_eq!(stage.book(), ["buy", "sell"]);
    // Touching is not enough.
    stage.candle("89000", "91000", "90000");
    assert_eq!(stage.book(), ["buy", "sell"]);
    stage.candle("88999", "91000", "90000");
    assert_eq!(stage.book(), ["sell"]);
    stage.flat("90000");
    stage.candle("90000", "90501", "90000");
    assert_eq!(stage.book(), [""; 0]);
    let ledger = stage.engine_ref().ledger("test").unwrap();
    // Bought at 89000, sold at 90500, with 0.015% of each.
    assert_eq!(ledger.realized_pnl, number("1.5"));
    assert_eq!(ledger.fees, number("0.026925"));

    stage.flat("90000");
    assert_eq!(stage.simulation.venue.position("BTC"), number("0.001"));
    assert_eq!(
        rejections(&stage.simulation, "test"),
        [
            ("refused".into(), "bad-alo-px".into()),
            ("touching".into(), "ioc-cancel".into())
        ]
    );
    assert_consistent(&stage.simulation, "test");
}

/// Its high and low may have been before the order.
#[test]
fn a_candle_that_was_open_already_counts_only_with_its_close() {
    let mut stage = Stage::new(
        "start leverage l 1
        candle-1 timer half 30000
        half-fired place buy buy 0.001 89000 gtc",
    );
    stage.flat("90000");
    stage.candle("80000", "90000", "90000");
    assert_eq!(stage.book(), ["buy"]);
    stage.candle("80000", "90000", "90000");
    assert_eq!(stage.book(), [""; 0]);
}

#[test]
fn the_exchange_refuses_what_hyperliquid_would() {
    let mut stage = Stage::new(
        "start leverage l 1
        candle-1 place lot buy 0.0010001 90000 gtc
        candle-1 place tick buy 0.001 89000.5 gtc
        candle-1 place value buy 0.0001 90000 gtc
        candle-1 place reduce sell 0.001 91000 gtc reduce-only",
    );
    stage.flat("90000");
    let expected = [
        ("reduce", "reduce-only"),
        ("lot", "lot-size"),
        ("tick", "tick"),
        ("value", "min-trade-ntl"),
    ]
    .map(|(key, code)| (key.to_owned(), code.to_owned()));
    assert_eq!(rejections(&stage.simulation, "test"), expected);
}

// ---- Starting ----

#[test]
fn an_envelope_for_something_else_does_not_start_anything() {
    let (strategy, params) = puppet("");
    let good = envelope(&strategy, &params);
    let other = Hash::of(b"other");
    let change = |change: &dyn Fn(&mut Envelope)| {
        let mut envelope = good.clone();
        change(&mut envelope);
        envelope
    };
    let mut engine = Engine::open(Store::in_memory().unwrap()).unwrap();
    let mut start = |id: &str, envelope: Envelope| {
        engine
            .start(
                Origin::Phone,
                id,
                START,
                strategy.clone(),
                envelope,
                &params,
                markets(),
                vec![],
            )
            .map(drop)
    };
    // Each of the five fields counts.
    for envelope in [
        change(&|envelope| envelope.strategy.publisher = "other".into()),
        change(&|envelope| envelope.strategy.id = "other".into()),
        change(&|envelope| envelope.strategy.version = "0.1.1".into()),
        change(&|envelope| envelope.strategy.component_hash = other),
        change(&|envelope| envelope.strategy.manifest_hash = other),
    ] {
        assert_eq!(refused(start("test", envelope)), Refusal::StrategyMismatch);
    }
    for envelope in [
        change(&|envelope| envelope.params_hash = other),
        change(&|envelope| envelope.markets = vec!["ETH".into()]),
        change(&|envelope| envelope.markets.push("ETH".into())),
    ] {
        assert_eq!(refused(start("test", envelope)), Refusal::ParamsMismatch);
    }
    for envelope in [
        change(&|envelope| envelope.markets.clear()),
        change(&|envelope| envelope.markets.push("BTC".into())),
        change(&|envelope| envelope.allocated_usdc = Decimal::ZERO),
        change(&|envelope| envelope.max_leverage = 0),
        change(&|envelope| envelope.max_open_orders = 0),
        change(&|envelope| envelope.max_drawdown_percent = Decimal::ZERO),
        change(&|envelope| envelope.max_drawdown_percent = number("100.1")),
    ] {
        assert_eq!(refused(start("test", envelope)), Refusal::InvalidEnvelope);
    }

    start("test", good.clone()).unwrap();
    assert_eq!(
        refused(start("test", good.clone())),
        Refusal::DeploymentExists
    );
    assert_eq!(refused(start("second", good.clone())), Refusal::MarketInUse);
}

#[test]
fn a_restart_with_another_strategy_is_refused() {
    let mut stage = Stage::new("");
    let store = std::mem::replace(
        stage.engine(),
        Engine::open(Store::in_memory().unwrap()).unwrap(),
    )
    .into_store();
    let mut engine = Engine::open(store).unwrap();
    assert!(matches!(
        engine.load("test", DCA.clone()),
        Err(Error::OtherStrategy { .. })
    ));
}

#[test]
fn funding_counts() {
    let mut stage = Stage::new(HOLD);
    stage.flat("90000");
    let funding = |time| {
        EventPayload::Funding(Funding {
            market: "BTC".into(),
            amount: number("-0.25"),
            position_size: number("0.001"),
            rate: number("0.0001"),
            time,
        })
    };
    let time = stage.now() + 1;
    for _ in 0..2 {
        let payload = funding(time);
        stage
            .simulation
            .input("test", Input::Event { time, payload })
            .unwrap();
    }
    let ledger = stage.engine_ref().ledger("test").unwrap();
    assert_eq!(ledger.funding, number("-0.25"), "told twice, counted once");
    assert_eq!(
        stage.simulation.venue.isolated_margin("BTC"),
        Some(number("89.7095"))
    );
    assert_eq!(ledger.equity(number("1000")), number("999.7095"));
}

#[test]
fn unexpected_input_is_refused() {
    let mut stage = Stage::new(HOLD);
    let now = stage.now();
    let fill = EventPayload::Stop(keeper_events::StopCause::Paused);
    assert!(stage.engine().handle("test", now, fill.clone()).is_err());
    let input = Input::Event {
        time: now,
        payload: fill,
    };
    assert!(matches!(
        stage.simulation.input("test", input),
        Err(SimulationError::Unexpected)
    ));
}

// ---- What the outside gets wrong ----

/// With a buy order that stays on the book.
fn with_a_resting_order() -> Stage {
    let script = format!("{HOLD}\ncandle-2 place resting buy 0.001 80000 gtc");
    let mut stage = Stage::new(&script);
    stage.flat("90000");
    stage.flat("90000");
    assert_eq!(stage.book(), ["resting"]);
    stage
}

#[test]
fn nothing_is_opened_while_the_clock_is_wrong() {
    let mut simulation = start_dca(Store::in_memory().unwrap(), dca_envelope());
    simulation.engine.trust_clock(false);
    run(&mut simulation, "dca", &rising()[..2]);
    assert_eq!(simulation.venue.sent(), []);
    let codes: BTreeSet<_> = rejections(&simulation, "dca")
        .into_iter()
        .map(|(_, code)| code)
        .collect();
    assert_eq!(codes, [crate::gate::code::CLOCK_NOT_TRUSTED.into()].into());

    simulation.engine.trust_clock(true);
    run(&mut simulation, "dca", &rising()[2..]);
    assert_eq!(orders(&simulation).len(), 4);
    assert_consistent(&simulation, "dca");
}

#[test]
fn what_reduces_risk_goes_out_with_any_clock() {
    let mut stage = with_a_resting_order();
    stage.engine().trust_clock(false);
    stage.pause();
    stage.simulation.exchange().unwrap();
    assert!(stage.book().is_empty());
}

/// The clock ran a day ahead, something was logged, and then it was set right.
#[test]
fn a_log_from_the_future_opens_nothing_until_the_clock_gets_there() {
    let mut simulation = start_dca(Store::in_memory().unwrap(), dca_envelope());
    let later = START + 24 * 60 * MINUTE;
    let from_the_future = EventPayload::CandleClosed(candle(24 * 60, "90000", "90000", "90000"));
    simulation
        .engine
        .handle("dca", later, from_the_future)
        .unwrap();
    assert_eq!(simulation.engine.next_request(START + 1).unwrap(), None);
    let [(key, code)] = &rejections(&simulation, "dca")[..] else {
        panic!("only the leverage was asked for");
    };
    assert_eq!((&key[..], &code[..]), ("leverage-1", "clock-not-trusted"));
}

#[test]
fn no_nonce_is_used_twice_even_if_the_clock_goes_back() {
    let mut stage = with_a_resting_order();
    stage.pause();
    let long_ago = START - 60 * MINUTE;
    let last = stage.engine_ref().store().last_nonce().unwrap().unwrap();
    assert!(last >= START);
    let request = stage.engine().next_request(long_ago).unwrap().unwrap();
    assert_eq!(request.nonce, last + 1);
    let answer = Answer::Unknown;
    let unanswered = stage.engine().answered(long_ago, request.id, answer);
    unanswered.unwrap();
    // It is still known when the request has to be looked up.
    assert_eq!(stage.engine_ref().unresolved().unwrap(), [request]);
}

/// Before, the first of these panicked, and again after every restart.
#[test]
fn numbers_too_large_to_calculate_with_do_not_get_into_the_ledger() {
    let mut stage = Stage::new(HOLD);
    stage.flat("90000");
    let now = stage.now();
    let largest = Decimal::MAX;
    let engine = stage.engine();
    assert!(matches!(
        engine.mark_price(now, "BTC", largest, now),
        Err(Error::ImplausibleNumber(_))
    ));
    let mut bad = candle(1, "1", "1", "1");
    bad.close = largest;
    assert!(matches!(
        engine.handle("test", now, EventPayload::CandleClosed(bad)),
        Err(Error::ImplausibleNumber(_))
    ));
    assert_eq!(stage.pause_reasons(), []);

    let events = stage.engine_ref().store().log("test", 0).unwrap();
    let key = events.iter().find_map(|entry| match &entry.event.payload {
        EventPayload::IntentResult(result) => Some(result.key.clone()),
        _ => None,
    });
    let fill = EventPayload::Fill(keeper_events::Fill {
        order: key.unwrap(),
        market: "BTC".into(),
        side: keeper_events::Side::Buy,
        price: largest,
        size: number("2"),
        fee: Decimal::ZERO,
        fee_token: "USDC".into(),
        closed_pnl: Decimal::ZERO,
        liquidity: keeper_events::Liquidity::Taker,
        trade_id: 1,
        time: now,
    });
    stage.engine().handle("test", now, fill).unwrap();
    assert_eq!(stage.pause_reasons(), [PauseReason::PositionMismatch]);

    let stage = stage.restart();
    assert_eq!(stage.pause_reasons(), [PauseReason::PositionMismatch]);
    let huge = vec![Position {
        market: "BTC".into(),
        size: largest,
        entry_price: largest,
    }];
    let mut engine = stage.simulation.engine;
    assert!(matches!(
        engine.resume("test", now, markets(), huge, true),
        Err(Error::ImplausibleNumber(_))
    ));
}

#[test]
fn settled_funding_received_after_a_close_changes_cash_once() {
    let mut stage = Stage::new(&format!(
        "{HOLD}candle-2 place exit sell 0.001 89000 ioc reduce-only"
    ));
    stage.flat("90000");
    stage.flat("90000");
    assert_eq!(stage.simulation.venue.position("BTC"), Decimal::ZERO);
    let time = stage.now() + 1;
    let payment = Input::Event {
        time,
        payload: EventPayload::Funding(Funding {
            market: "BTC".into(),
            amount: number("-0.25"),
            position_size: number("0.001"),
            rate: number("0.0001"),
            time,
        }),
    };
    stage.simulation.input("test", payment.clone()).unwrap();
    let mut stage = stage.restart();
    stage.simulation.input("test", payment).unwrap();
    let ledger = stage.engine_ref().ledger("test").unwrap();
    assert_eq!(ledger.funding, number("-0.25"));
    assert_eq!(ledger.equity(number("1000")), number("999.669"));
    assert_eq!(stage.simulation.venue.available(), Some(number("999.669")));
    assert_eq!(
        stage.simulation.venue.isolated_margin("BTC"),
        Some(Decimal::ZERO)
    );
    assert_consistent(&stage.simulation, "test");
}

#[test]
fn funding_belongs_to_the_deployment_trading_the_market() {
    let mut stage = Stage::new(HOLD);
    let (strategy, params) = puppet("");
    let params = params.replace("BTC", "ETH");
    let envelope = Envelope {
        markets: vec!["ETH".into()],
        ..envelope(&strategy, &params)
    };
    let mut eth = markets();
    eth[0].market = "ETH".into();
    stage
        .engine()
        .start(
            Origin::Phone,
            "other",
            START,
            strategy,
            envelope,
            &params,
            eth,
            vec![],
        )
        .unwrap();
    stage.flat("90000");
    let before = stage.now();
    let time = before + 1;
    let rate = Input::FundingRate {
        time,
        market: "BTC".into(),
        oracle_price: number("90000"),
        rate: number("0.001"),
    };
    let payment = Input::Event {
        time,
        payload: EventPayload::Funding(Funding {
            market: "BTC".into(),
            amount: number("-0.25"),
            position_size: number("0.001"),
            rate: number("0.0001"),
            time,
        }),
    };
    for input in [rate.clone(), payment] {
        assert!(stage.simulation.input("other", input).is_err());
        assert_eq!(stage.now(), before);
        assert_eq!(
            stage.simulation.venue.isolated_margin("BTC"),
            Some(number("89.9595"))
        );
        assert_eq!(
            stage.engine_ref().ledger("other").unwrap().funding,
            Decimal::ZERO
        );
    }
    stage.simulation.input("test", rate).unwrap();
    assert_eq!(
        stage.engine_ref().ledger("test").unwrap().funding,
        number("-0.09")
    );
    assert_eq!(
        stage.simulation.venue.isolated_margin("BTC"),
        Some(number("89.8695"))
    );
}

#[test]
fn historical_funding_settles_once_and_reaches_the_strategy() {
    let mut stage = Stage::new(HOLD);
    stage.flat("90000");
    let time = stage.now() + 1;
    let line = format!(
        r#"{{"funding-rate":{{"time":{time},"market":"BTC","oracle_price":"88000","rate":"0.001"}}}}"#
    );
    let input: Input = serde_json::from_str(&line).unwrap();
    let steps = stage.simulation.input("test", input.clone()).unwrap();
    let EventPayload::Funding(payment) = &steps[0].event.payload else {
        panic!("expected funding")
    };
    assert_eq!(payment.amount, number("-0.088"));
    assert_eq!(payment.position_size, number("0.001"));
    assert_eq!(payment.time, time);
    assert_eq!(payment.rate, number("0.001"));
    assert!(stage.heard().contains(&"funding".into()));
    stage.simulation.input("test", input).unwrap();
    let ledger = stage.engine_ref().ledger("test").unwrap();
    assert_eq!(ledger.funding, number("-0.088"));
    assert_eq!(ledger.equity(number("1000")), number("999.8715"));
    assert_eq!(
        stage.simulation.venue.isolated_margin("BTC"),
        Some(number("89.8715"))
    );
    assert_eq!(stage.simulation.venue.available(), Some(number("910")));
    let mut stage = stage.restart();
    stage
        .simulation
        .input(
            "test",
            Input::Event {
                time,
                payload: EventPayload::Funding(Funding {
                    market: "BTC".into(),
                    amount: number("-0.088"),
                    position_size: number("0.001"),
                    rate: number("0.001"),
                    time,
                }),
            },
        )
        .unwrap();
    assert_eq!(
        stage.engine_ref().ledger("test").unwrap().funding,
        number("-0.088")
    );
    assert_eq!(
        stage.simulation.venue.isolated_margin("BTC"),
        Some(number("89.8715"))
    );
}

#[test]
fn a_liquidation_is_booked_once_and_stops_the_stale_strategy() {
    let mut stage = Stage::new(
        "start leverage l 2
        candle-1 place entry buy 0.01 91000 ioc stop guard 40000
        candle-2 place resting buy 0.001 10000 gtc
        candle-4 place again buy 0.001 91000 ioc",
    );
    stage.flat("90000");
    stage.flat("90000");
    assert_eq!(stage.book(), ["guard", "resting"]);
    stage.flat("45611");
    assert_eq!(stage.simulation.venue.position("BTC"), number("0.01"));
    stage.flat("45610");
    assert_eq!(stage.simulation.venue.position("BTC"), Decimal::ZERO);
    assert!(stage.book().is_empty());
    let mut stage = stage.restart();
    stage.flat("90000");
    let ledger = stage.engine_ref().ledger("test").unwrap();
    assert_eq!(ledger.markets()["BTC"].holding.size, Decimal::ZERO);
    assert_eq!(ledger.equity(number("1000")), number("550"));
    assert_eq!(ledger.realized_pnl, number("-443.9"));
    assert_eq!(ledger.forfeited_margin, number("5.695"));
    assert_eq!(ledger.liquidations, 1);
    assert_eq!(ledger.fills, 1);
    assert_eq!(stage.simulation.venue.arrived().len(), 2);
    assert_eq!(stage.pause_reasons(), [PauseReason::PositionMismatch]);
    assert_eq!(refused(stage.resume()), Refusal::PositionMismatch);
    assert_consistent(&stage.simulation, "test");
}

#[test]
fn a_new_position_faces_the_close_and_only_the_close_of_its_entry_bar() {
    for (low, close, stop, liquidations, fills, position) in [
        ("44000", "89000", "46000", 0, 1, "0.01"),
        ("44000", "45000", "46000", 0, 2, "0"),
        ("42000", "45000", "45000", 1, 1, "0"),
    ] {
        let mut stage = Stage::new(&format!(
            "start leverage l 2
            candle-1 place entry buy 0.01 90000 gtc stop guard {stop}
            candle-1 place later buy 0.001 43000 gtc"
        ));
        stage.flat("91000");
        let mut bar = candle(1, low, "91000", close);
        bar.open = number("91000");
        stage.simulation.input("test", at_close(bar)).unwrap();
        let ledger = stage.engine_ref().ledger("test").unwrap();
        assert_eq!(
            ledger.liquidations, liquidations,
            "close {close}, stop {stop}"
        );
        assert_eq!(ledger.fills, fills, "close {close}, stop {stop}");
        assert_eq!(stage.simulation.venue.position("BTC"), number(position));
        if liquidations == 1 {
            assert_eq!(ledger.equity(number("1000")), number("550"));
            assert!(stage.book().is_empty());
        }
        assert_consistent(&stage.simulation, "test");
    }
}

#[test]
fn a_stop_at_maintenance_does_not_preempt_liquidation() {
    let mut stage = Stage::new(
        "start leverage l 2
        candle-1 place entry buy 0.01 91000 ioc stop guard 46978",
    );
    stage
        .simulation
        .venue
        .set_margin_tiers("BTC", &[(Decimal::ZERO, 40), (Decimal::ONE, 11)])
        .unwrap();
    stage.flat("90000");
    let time = stage.now() + 1;
    let payment = EventPayload::Funding(Funding {
        market: "BTC".into(),
        position_size: number("0.01"),
        amount: number("1.94568181818181818181818184"),
        rate: number("-0.002"),
        time,
    });
    stage
        .simulation
        .input(
            "test",
            Input::Event {
                time,
                payload: payment,
            },
        )
        .unwrap();
    // The recurring tier rate makes the inverted threshold slightly lower.
    let venue = &stage.simulation.venue;
    let stop = number("46978");
    assert_eq!(
        venue.isolated_margin("BTC").unwrap() - number("430.22"),
        venue.maintenance_margin("BTC", stop).unwrap()
    );
    assert_eq!(venue.liquidation_price("BTC"), Some(stop));
    stage.candle("46000", "91000", "90000");
    let ledger = stage.engine_ref().ledger("test").unwrap();
    assert_eq!(ledger.liquidations, 1);
    assert_eq!(ledger.fills, 1);
    assert_eq!(ledger.realized_pnl, number("-430.22"));
    assert_consistent(&stage.simulation, "test");
}

#[test]
fn liquidation_takes_priority_over_same_bar_orders_except_for_an_earlier_stop() {
    for (stop, liquidations) in [("46000", 0), ("45610", 1)] {
        let mut stage = Stage::new(&format!(
            "start leverage l 2
            candle-1 place entry buy 0.01 91000 ioc stop guard {stop}
            candle-2 place resting buy 0.001 45000 gtc"
        ));
        stage.flat("90000");
        stage.flat("90000");
        let mut bar = candle(2, "44000", "91000", "89000");
        bar.open = number("90000");
        stage.simulation.input("test", at_close(bar)).unwrap();
        let ledger = stage.engine_ref().ledger("test").unwrap();
        assert_eq!(ledger.liquidations, liquidations);
        if liquidations == 1 {
            assert_eq!(ledger.markets()["BTC"].holding.size, Decimal::ZERO);
            assert_eq!(ledger.realized_pnl, number("-443.9"));
            assert!(stage.book().is_empty());
        } else {
            assert_eq!(ledger.realized_pnl, number("-440"));
        }
        assert_consistent(&stage.simulation, "test");
    }
}

#[test]
fn funding_may_trigger_liquidation_before_a_strategy_order_reaches_the_venue() {
    let mut stage = Stage::new(
        "start leverage l 2
        candle-1 place entry buy 0.01 91000 ioc stop guard 40000
        funding place stale buy 0.001 91000 ioc",
    );
    stage.flat("90000");
    stage.flat("45611");
    let time = stage.now() + 1;
    let input = Input::FundingRate {
        time,
        market: "BTC".into(),
        oracle_price: number("90000"),
        rate: number("0.0001"),
    };
    stage.simulation.input("test", input).unwrap();
    assert_eq!(stage.simulation.venue.position("BTC"), Decimal::ZERO);
    let ledger = stage.engine_ref().ledger("test").unwrap();
    assert_eq!(ledger.liquidations, 1);
    assert_eq!(ledger.funding, number("-0.09"));
    assert_eq!(ledger.equity(number("1000")), number("550"));
    assert_eq!(stage.simulation.venue.arrived().len(), 1);
    assert!(stage.book().is_empty());
    assert_consistent(&stage.simulation, "test");
}

#[test]
fn a_caller_cannot_inject_a_liquidation_into_a_deployment() {
    let mut stage = Stage::new(HOLD);
    stage.flat("90000");
    let time = stage.now() + 1;
    let payload = EventPayload::Liquidation(keeper_events::Liquidation {
        market: "BTC".into(),
        side: keeper_events::Side::Sell,
        price: number("90000"),
        size: number("0.001"),
        gross_pnl: Decimal::ZERO,
        forfeited_margin: number("90"),
        trade_id: 99,
        time,
    });
    assert!(stage.engine().handle("test", time, payload).is_err());
    assert_eq!(stage.engine_ref().ledger("test").unwrap().liquidations, 0);
    assert_consistent(&stage.simulation, "test");
}
