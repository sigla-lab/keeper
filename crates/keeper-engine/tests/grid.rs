//! Runs the grid component through the same host and exchange as a candle replay.

use std::sync::{Arc, LazyLock};

use keeper_engine::simulation::{Fees, SimulatedVenue, Simulation};
use keeper_engine::{
    Engine, Envelope, Hash, Limits, Origin, Package, Store, Strategy, StrategyHost, StrategyVersion,
};
use keeper_events::{Decimal, MarketClass, MarketInfo, OrderKind, Side, TimeInForce};
use keeper_strategy_build::Source;
use serde_json::{Value, json};

const START: u64 = 1_767_225_600_000;

static GRID: LazyLock<Arc<Strategy>> = LazyLock::new(|| {
    let component =
        keeper_strategy_build::component(Source::Package("keeper-strategy-grid")).unwrap();
    let package = Package::new(
        include_str!("../../../strategies/grid/manifest.json"),
        component,
    )
    .unwrap();
    Arc::new(
        StrategyHost::new(Limits::LIVE)
            .unwrap()
            .compile(&package)
            .unwrap(),
    )
});

fn params() -> Value {
    json!({
        "market": "ETH", "direction": "long", "lower": "100", "upper": "140",
        "grids": 4, "investment": "281.4", "leverage": 2, "stop_loss": "90",
        "entry_slippage": "0.5", "market_size_decimals": 2, "market_max_leverage": 25,
        "maker_rate": "0.00015", "taker_rate": "0.00045",
        "tier_2_notional": "0", "tier_2_max_leverage": 0,
        "tier_3_notional": "0", "tier_3_max_leverage": 0
    })
}

fn number(s: &str) -> Decimal {
    s.parse().unwrap()
}

fn market(mark: &str) -> MarketInfo {
    MarketInfo {
        market: "ETH".into(),
        class: MarketClass::Perp,
        size_decimals: 2,
        max_leverage: Some(25),
        mark_price: Some(number(mark)),
    }
}

fn deploy(
    engine: &mut Engine,
    params: &Value,
    market: MarketInfo,
) -> Result<Vec<keeper_engine::Step>, keeper_engine::Error> {
    // Keep the envelope valid when testing a zero investment in the parameters.
    let allocated_usdc = number(params["investment"].as_str().unwrap()).max(Decimal::ONE);
    let max_open_orders = 2 * u32::try_from(params["grids"].as_u64().unwrap()).unwrap() + 2;
    let params = params.to_string();
    let envelope = Envelope {
        strategy: StrategyVersion::of(&GRID),
        markets: vec!["ETH".into()],
        allocated_usdc,
        max_leverage: 2,
        max_open_orders,
        max_drawdown_percent: number("50"),
        params_hash: Hash::of(params.as_bytes()),
    };
    engine.start(
        Origin::Phone,
        "grid",
        START,
        GRID.clone(),
        envelope,
        &params,
        vec![market],
        vec![],
    )
}

fn venue(mark: &str) -> SimulatedVenue {
    let fees = Fees {
        maker: number("0.00025"),
        taker: number("0.00055"),
    };
    SimulatedVenue::new(vec![market(mark)], fees)
}

fn start(mark: &str) -> Simulation {
    let mut engine = Engine::open(Store::in_memory().unwrap()).unwrap();
    deploy(&mut engine, &params(), market(mark)).unwrap();
    let mut run = Simulation::new(engine, venue(mark), START);
    run.exchange().unwrap();
    run
}

#[test]
fn the_start_mark_selects_the_current_grid_and_those_below_it() {
    let run = start("110");
    let orders = run.venue.arrived();
    assert_eq!(orders.len(), 2);
    for ((_, order), price) in orders.iter().zip(["100", "110"]) {
        let OrderKind::Limit(limit) = &order.kind else {
            panic!("expected a limit")
        };
        assert_eq!(limit.price, number(price));
        assert_eq!(limit.time_in_force, TimeInForce::Gtc);
        assert_eq!(order.side, Side::Buy);
        assert!(!order.reduce_only);
        assert_eq!(order.size, Decimal::ONE);
        let stop = order.attached_stop.as_ref().unwrap();
        assert_eq!(stop.trigger_price, number("90"));
        assert_ne!(stop.key, order.key);
    }
}

fn flat(now: u64, price: &str) -> keeper_events::Candle {
    use keeper_events::{Candle, CandleInterval};
    let open_time = now + 1;
    let close_time = open_time + 59_999;
    let price = number(price);
    Candle {
        market: "ETH".into(),
        interval: CandleInterval::M1,
        open_time,
        close_time,
        open: price,
        high: price,
        low: price,
        close: price,
        volume: Decimal::ONE,
        trades: 1,
    }
}

fn candle(run: &mut Simulation, price: &str) -> Vec<keeper_engine::Step> {
    let candle = flat(run.now(), price);
    run.input(
        "grid",
        keeper_engine::replay::Input::Event {
            time: candle.close_time,
            payload: keeper_events::EventPayload::CandleClosed(candle),
        },
    )
    .unwrap()
}

#[test]
fn a_partial_entry_waits_for_the_last_fill_before_placing_one_full_exit() {
    let mut run = start("105");
    run.venue.limit_next_fill_to(number("0.4"));
    candle(&mut run, "99");
    assert_eq!(run.venue.position("ETH"), number("0.4"));
    assert_eq!(run.venue.arrived().len(), 1);
    candle(&mut run, "99");
    let [(_, entry), (_, exit)] = run.venue.arrived() else {
        panic!("expected one exit")
    };
    assert_eq!(exit.size, entry.size);
    assert_eq!(exit.side, Side::Sell);
    assert!(exit.reduce_only);
    assert!(exit.attached_stop.is_none());
    let OrderKind::Limit(limit) = &exit.kind else {
        panic!("expected a limit")
    };
    assert_eq!(limit.price, number("110"));
    assert_eq!(limit.time_in_force, TimeInForce::Gtc);
    let ledger = run.engine.ledger("grid").unwrap();
    assert!(ledger.open_orders().any(|order| order.terms.key
        == entry.attached_stop.as_ref().unwrap().key
        && !order.waiting_for_parent()));
}

fn view(run: &Simulation) -> Value {
    serde_json::from_str(run.engine.deployment("grid").unwrap().view().unwrap()).unwrap()
}

#[test]
fn a_round_releases_its_stop_before_the_next_entry_and_books_each_fee_once() {
    use keeper_engine::Outcome;
    use keeper_events::{EventPayload, Intent, OrderStatus};
    let mut run = start("115");
    let entry = &run.venue.arrived()[0].1;
    let stop = entry.attached_stop.as_ref().unwrap().key.clone();
    candle(&mut run, "99");
    let steps = candle(&mut run, "111");
    let mut sequence = Vec::new();
    for step in steps {
        if let EventPayload::OrderUpdate(update) = &step.event.payload
            && update.order == stop
            && update.status == OrderStatus::Canceled
        {
            sequence.push("canceled");
        }
        if let Outcome::Evaluated(intents) = step.outcome {
            for intent in intents {
                match intent {
                    Intent::CancelOrder(cancel) if cancel.order == stop => sequence.push("cancel"),
                    Intent::PlaceOrder(order) if !order.reduce_only => sequence.push("open"),
                    _ => {}
                }
            }
        }
    }
    assert_eq!(sequence, ["cancel", "canceled", "open"]);
    assert_eq!(view(&run)["grid_profit"], "9.9475");
    assert_eq!(view(&run)["completed_rounds"], 1);
    assert_eq!(
        view(&run)["cells"],
        json!([
            {"state":"opening","round":2}, {"state":"closing","round":1},
            {"state":"idle","round":1}, {"state":"idle","round":1}
        ])
    );
    candle(&mut run, "99");
    candle(&mut run, "121");
    // Two 100 -> 110 rounds and one 110 -> 120, each at 0.025% per side.
    assert_eq!(view(&run)["grid_profit"], "29.8375");
    assert_eq!(view(&run)["completed_rounds"], 3);
    assert_eq!(run.venue.position("ETH"), Decimal::ZERO);
    assert_eq!(run.venue.open_orders().count(), 4);
    let keys: Vec<_> = run
        .venue
        .arrived()
        .iter()
        .map(|(_, order)| order.key.to_string())
        .collect();
    assert_eq!(
        keys,
        [
            "0-1-open-1",
            "1-1-open-1",
            "0-1-close-1",
            "1-1-close-1",
            "0-2-open-1",
            "0-2-close-1",
            "1-2-open-1",
            "0-3-open-1"
        ]
    );
}

#[test]
fn crossing_the_exit_at_placement_uses_the_better_price_and_taker_fee() {
    use keeper_events::{EventPayload, Liquidity};
    let mut run = start("105");
    let open_time = START + 1;
    let close_time = open_time + 59_999;
    let steps = run
        .input(
            "grid",
            keeper_engine::replay::Input::Event {
                time: close_time,
                payload: EventPayload::CandleClosed(keeper_events::Candle {
                    market: "ETH".into(),
                    interval: keeper_events::CandleInterval::M1,
                    open_time,
                    close_time,
                    open: number("105"),
                    high: number("112"),
                    low: number("99"),
                    close: number("112"),
                    volume: Decimal::ONE,
                    trades: 2,
                }),
            },
        )
        .unwrap();
    let fills: Vec<_> = steps
        .iter()
        .filter_map(|step| match &step.event.payload {
            EventPayload::Fill(fill) => Some((fill.price, fill.liquidity, fill.fee)),
            _ => None,
        })
        .collect();
    assert_eq!(
        fills,
        [
            (number("100"), Liquidity::Maker, number("0.025")),
            (number("112"), Liquidity::Taker, number("0.0616")),
        ]
    );
    assert_eq!(view(&run)["grid_profit"], "11.9134");
    assert_eq!(view(&run)["completed_rounds"], 1);
    assert_eq!(
        run.venue.open_orders().count(),
        2,
        "{:?}",
        run.engine.store().log("grid", 4)
    );
}

#[test]
fn a_partial_exit_does_not_book_a_round_or_replace_its_stop() {
    let mut run = start("105");
    candle(&mut run, "99");
    run.venue.limit_next_fill_to(number("0.4"));
    candle(&mut run, "111");
    assert_eq!(view(&run)["grid_profit"], "0");
    assert_eq!(view(&run)["completed_rounds"], 0);
    assert_eq!(run.venue.open_orders().count(), 2);
    assert_eq!(run.venue.position("ETH"), number("0.6"));
    candle(&mut run, "111");
    assert_eq!(view(&run)["grid_profit"], "9.9475");
    assert_eq!(view(&run)["completed_rounds"], 1);
}

#[test]
fn invalid_parameters_leave_no_deployment_or_writes() {
    let mut engine = Engine::open(Store::in_memory().unwrap()).unwrap();
    for (changes, reason) in [
        (json!({"lower":"0"}), "positive"),
        (json!({"upper":"100"}), "above"),
        (json!({"lower":"100.001"}), "precision"),
        (json!({"stop_loss":"90.00001"}), "precision"),
        (json!({"upper":"100.02"}), "overlap"),
        (json!({"stop_loss":"100"}), "outside"),
        (json!({"direction":"short","stop_loss":"140"}), "outside"),
        (json!({"leverage":26}), "leverage"),
        (json!({"investment":"0"}), "positive"),
        (json!({"investment":"1"}), "margin"),
        (json!({"investment":"28.14"}), "lower"),
        (json!({"investment":"30.954"}), "stop"),
        (json!({"leverage": 10}), "liquidation"),
        // At 120.06 the equity is 4.002 USDC, exactly 1/6 of the
        // 24.012 notional. Dividing by the repeating rate can hide the tie.
        (
            json!({"lower":"190","upper":"230","grids":2,"investment":"23.115","market_max_leverage":3,"stop_loss":"120.06"}),
            "liquidation",
        ),
        // The four entries average 98. With zero maker fee and 2x leverage
        // a 2% maintenance rate puts liquidation exactly at 50.
        (
            json!({"lower":"86","upper":"118","stop_loss":"50","maker_rate":"-0.0001"}),
            "liquidation",
        ),
        // The last cell earns 2 before two 0.5% fees on 199 and 201.
        (
            json!({"lower":"193","upper":"201","maker_rate":"0.0049"}),
            "profit",
        ),
        (json!({"upper":"100.04"}), "profit"),
        (json!({"tier_2_notional":"1"}), "tier"),
        (
            json!({"tier_3_notional":"1","tier_3_max_leverage":5}),
            "tier",
        ),
        (
            json!({"tier_2_notional":"100","tier_2_max_leverage":1}),
            "leverage",
        ),
        (
            json!({"tier_2_notional":"562.8","tier_2_max_leverage":1}),
            "leverage",
        ),
    ] {
        let mut p = params();
        p.as_object_mut()
            .unwrap()
            .extend(changes.as_object().unwrap().clone());
        let error = deploy(&mut engine, &p, market("115"))
            .unwrap_err()
            .to_string();
        assert!(error.contains(reason), "{changes}: {error}");
        assert_eq!(engine.deployments().count(), 0);
        assert!(engine.next_request(START).unwrap().is_none());
    }
}

#[test]
fn a_paused_grid_can_finish_an_exit_without_reopening() {
    let mut run = start("105");
    candle(&mut run, "99");
    let _ = run
        .engine
        .pause(
            "grid",
            run.now(),
            keeper_engine::PauseReason::Requested,
            "pause",
        )
        .unwrap();
    let steps = candle(&mut run, "111");
    assert_eq!(view(&run)["completed_rounds"], 1);
    assert_eq!(run.venue.position("ETH"), Decimal::ZERO);
    assert!(steps.iter().all(|step| {
        match &step.outcome {
            keeper_engine::Outcome::Evaluated(intents) => intents
                .iter()
                .all(|intent| !matches!(intent, keeper_events::Intent::PlaceOrder(_))),
            _ => true,
        }
    }));
}

#[test]
fn an_invalid_start_never_sends_leverage_or_reserves_a_market() {
    for info in [
        MarketInfo {
            mark_price: None,
            ..market("105")
        },
        MarketInfo {
            size_decimals: 3,
            ..market("105")
        },
        MarketInfo {
            max_leverage: Some(20),
            ..market("105")
        },
        MarketInfo {
            class: MarketClass::Spot,
            ..market("105")
        },
        market("99"),
        market("141"),
    ] {
        let mut engine = Engine::open(Store::in_memory().unwrap()).unwrap();
        let steps = deploy(&mut engine, &params(), info).unwrap();
        assert_eq!(
            engine.deployment("grid").unwrap().status(),
            keeper_engine::Status::Ended
        );
        assert!(engine.next_request(START).unwrap().is_none());
        assert!(steps.iter().any(|step| matches!(&step.outcome, keeper_engine::Outcome::Controlled {intents, ..} if matches!(intents.as_slice(), [keeper_events::Intent::Notify(_)]))));
    }
}

#[test]
fn canceled_opening_legs_and_their_stops_never_create_an_exit_or_a_replacement() {
    let mut run = start("105");
    run.venue.limit_next_fill_to(number("0.4"));
    candle(&mut run, "99");
    let _ = run
        .engine
        .pause(
            "grid",
            run.now(),
            keeper_engine::PauseReason::Requested,
            "pause",
        )
        .unwrap();
    run.exchange().unwrap();
    assert_eq!(run.venue.open_orders().count(), 0);
    assert_eq!(run.venue.arrived().len(), 1);
    assert_eq!(view(&run)["cells"][0]["state"], "idle");
    assert_eq!(view(&run)["completed_rounds"], 0);
    assert_eq!(view(&run)["grid_profit"], "0");
}

#[test]
fn only_a_definitely_lost_request_gets_a_new_attempt() {
    use keeper_engine::simulation::Fault;
    let mut run = start("105");
    run.venue
        .inject([Some(Fault::RequestLost), Some(Fault::AnswerLost)]);
    candle(&mut run, "99");
    assert_eq!(run.venue.arrived()[1].1.key.to_string(), "0-1-close-2");
    assert_eq!(run.venue.position("ETH"), Decimal::ONE);
    candle(&mut run, "111");
    assert_eq!(view(&run)["grid_profit"], "9.9475");
    assert_eq!(run.venue.arrived().len(), 3);
    assert_eq!(run.engine.unresolved().unwrap(), []);
}

#[test]
fn repeated_lost_requests_pause_instead_of_looping() {
    let mut run = start("105");
    run.venue.inject(std::iter::repeat_n(
        Some(keeper_engine::simulation::Fault::RequestLost),
        3,
    ));
    candle(&mut run, "99");
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        keeper_engine::Status::Paused
    );
    assert_eq!(run.venue.sent().len(), 5);
    assert_eq!(run.venue.arrived().len(), 1);
}

/// Drop the engine at a single boundary, leaving the venue running. On reconnect
/// the venue resends all reports, including those already in the event log.
fn replay_with_restart(cut: usize) -> usize {
    use keeper_events::EventPayload;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("keeper.db");
    let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
    let mut venue = venue("115");
    deploy(&mut engine, &params(), market("115")).unwrap();

    let mut steps = 0;
    let mut checkpoint = |engine: &mut Engine, venue: &mut SimulatedVenue| {
        steps += 1;
        if steps != cut {
            return false;
        }
        let mut reopened = Engine::open(Store::open(&db).unwrap()).unwrap();
        reopened.load("grid", GRID.clone()).unwrap();
        *engine = reopened;
        venue.reconnect();
        true
    };
    checkpoint(&mut engine, &mut venue);
    let mut now = START;
    for price in [None, Some("99"), Some("111"), Some("99"), Some("121")] {
        if let Some(price) = price {
            let candle = flat(now, price);
            now = candle.close_time;
            venue.candle(&candle);
            checkpoint(&mut engine, &mut venue);
            engine
                .handle("grid", now, EventPayload::CandleClosed(candle))
                .unwrap();
            checkpoint(&mut engine, &mut venue);
        }
        loop {
            if let Some(report) = venue.next_report() {
                engine.handle("grid", now, report.payload).unwrap();
                checkpoint(&mut engine, &mut venue);
                continue;
            }
            if let Some(request) = engine.unresolved().unwrap().first() {
                engine
                    .answered(now, request.id, venue.look_up(request.id))
                    .unwrap();
                continue;
            }
            let Some(request) = engine.next_request(now).unwrap() else {
                break;
            };
            if checkpoint(&mut engine, &mut venue) {
                continue;
            }
            let answer = venue.send(&request, now);
            if checkpoint(&mut engine, &mut venue) {
                continue;
            }
            engine.answered(now, request.id, answer).unwrap();
            checkpoint(&mut engine, &mut venue);
        }
    }
    let deployment = engine.deployment("grid").unwrap();
    deployment.verify(engine.store()).unwrap();
    assert_eq!(
        deployment.status(),
        keeper_engine::Status::Running,
        "cut {cut}"
    );
    let view: Value = serde_json::from_str(deployment.view().unwrap()).unwrap();
    assert_eq!(view["grid_profit"], "29.8375", "cut {cut}");
    assert_eq!(view["completed_rounds"], 3, "cut {cut}");
    assert_eq!(venue.position("ETH"), Decimal::ZERO, "cut {cut}");
    assert_eq!(venue.open_orders().count(), 4, "cut {cut}");
    assert_eq!(venue.arrived().len(), 8, "cut {cut}");
    assert_eq!(
        venue
            .sent()
            .iter()
            .collect::<std::collections::BTreeSet<_>>()
            .len(),
        venue.sent().len()
    );
    steps
}

#[test]
fn every_restart_boundary_preserves_both_legs_and_all_rounds() {
    let boundaries = replay_with_restart(0);
    assert!(boundaries > 40);
    for cut in 1..=boundaries {
        replay_with_restart(cut);
    }
}

#[test]
fn random_paths_bound_exposure_and_only_credit_complete_rounds() {
    use keeper_events::EventPayload;
    use std::collections::BTreeMap;
    for mut seed in [91_u64, 173, 817] {
        let mut run = start("140");
        let mut cash = BTreeMap::new();
        let mut profit = Decimal::ZERO;
        let mut rounds = 0;
        for _ in 0..80 {
            // Repeatable prices above the stop, including gaps across several lines.
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            let price = (95 + (seed >> 32) % 52).to_string();
            for step in candle(&mut run, &price) {
                if let EventPayload::Fill(fill) = step.event.payload {
                    let key = fill.order.to_string();
                    let round = key
                        .rsplit_once('-')
                        .unwrap()
                        .0
                        .rsplit_once('-')
                        .unwrap()
                        .0
                        .to_owned();
                    let value = fill.size * fill.price;
                    match fill.side {
                        Side::Buy => {
                            assert!(cash.insert(round, -value - fill.fee).is_none());
                        }
                        Side::Sell => {
                            profit += cash.remove(&round).unwrap() + value - fill.fee;
                            rounds += 1;
                        }
                    }
                }
            }
            assert_eq!(
                run.engine.deployment("grid").unwrap().status(),
                keeper_engine::Status::Running,
                "price {price}"
            );
            assert_eq!(view(&run)["completed_rounds"], rounds);
            assert_eq!(number(view(&run)["grid_profit"].as_str().unwrap()), profit);
            let mut legs = [0; 4];
            let mut stops = [0; 4];
            let mut exits = Decimal::ZERO;
            for order in run.venue.open_orders() {
                let key = order.key.to_string();
                let index: usize = key.split_once('-').unwrap().0.parse().unwrap();
                match order.kind {
                    OrderKind::Limit(_) => {
                        legs[index] += 1;
                        if order.reduce_only {
                            exits += order.size;
                        }
                    }
                    OrderKind::Trigger(_) => stops[index] += 1,
                }
            }
            assert_eq!(legs, [1; 4]);
            assert_eq!(stops, [1; 4]);
            assert!(run.venue.open_orders().count() <= 2 * 4 + 2);
            assert!(exits <= run.venue.position("ETH"));
            assert_eq!(
                run.venue.position("ETH"),
                run.engine.ledger("grid").unwrap().markets()["ETH"]
                    .holding
                    .size
            );
        }
        assert!(rounds > 0);
    }
}

#[test]
fn a_hundred_cells_fit_in_one_live_evaluation_and_the_device_view() {
    let mut engine = Engine::open(Store::in_memory().unwrap()).unwrap();
    let mut p = params();
    p["grids"] = json!(100);
    p["investment"] = json!("7035");
    deploy(&mut engine, &p, market("140")).unwrap();
    let mut run = Simulation::new(engine, venue("140"), START);
    run.exchange().unwrap();
    assert_eq!(run.venue.arrived().len(), 100);
    assert_eq!(run.venue.open_orders().count(), 200);
    assert_eq!(view(&run)["cells"].as_array().unwrap().len(), 100);
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        keeper_engine::Status::Running
    );
}

#[test]
fn a_crossed_entry_uses_the_trade_price_and_signed_fee() {
    let mut engine = Engine::open(Store::in_memory().unwrap()).unwrap();
    deploy(&mut engine, &params(), market("105")).unwrap();
    let mut venue = SimulatedVenue::new(
        vec![market("105")],
        Fees {
            maker: number("-0.000025"),
            taker: number("0.00055"),
        },
    );
    // The market has moved through the entry by the time the order arrives.
    venue.candle(&flat(START - 60_000, "98"));
    let mut run = Simulation::new(engine, venue, START);
    let steps = run.exchange().unwrap();
    assert!(steps.iter().any(|step| matches!(&step.event.payload, keeper_events::EventPayload::Fill(fill)
        if fill.price == number("98") && fill.fee == number("0.0539") && fill.liquidity == keeper_events::Liquidity::Taker)));
    candle(&mut run, "111");
    // The resting exit earns a rebate. Neither the limit nor the estimated
    // maker fee from the parameters replaces the fill report.
    assert_eq!(view(&run)["grid_profit"], "11.94885");
}
