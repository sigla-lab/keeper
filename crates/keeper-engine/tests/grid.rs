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

fn two_cells() -> Value {
    let mut p = params();
    p["grids"] = json!(2);
    p["upper"] = json!("120");
    p["investment"] = json!("120.6");
    p
}

fn short() -> Value {
    let mut p = params();
    p["direction"] = json!("short");
    p["stop_loss"] = json!("150");
    p
}

fn start(mark: &str) -> Simulation {
    start_with(&params(), mark)
}

fn start_with(p: &Value, mark: &str) -> Simulation {
    start_with_steps(p, mark).0
}

fn start_with_steps(p: &Value, mark: &str) -> (Simulation, Vec<keeper_engine::Step>) {
    let mut engine = Engine::open(Store::in_memory().unwrap()).unwrap();
    deploy(&mut engine, p, market(mark)).unwrap();
    let mut run = Simulation::new(engine, venue(mark), START);
    let steps = run.exchange().unwrap();
    (run, steps)
}

#[test]
fn the_start_mark_selects_the_current_grid_and_those_below_it() {
    let run = start("110");
    let orders = run.venue.arrived();
    assert_eq!(orders.len(), 6);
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
    for (index, (_, order)) in orders[2..].iter().step_by(2).enumerate() {
        assert_eq!(order.key.to_string(), format!("{}-1-open-1", index + 2));
        assert_eq!(order.side, Side::Buy);
        assert_eq!(order.size, Decimal::ONE);
        assert!(!order.reduce_only);
        assert_eq!(
            order.attached_stop.as_ref().unwrap().trigger_price,
            number("90")
        );
        let OrderKind::Limit(limit) = &order.kind else {
            panic!("expected a limit")
        };
        assert_eq!(limit.time_in_force, TimeInForce::Ioc);
        assert_eq!(limit.price, number("110.55"));
    }
    for ((_, order), price) in orders[3..].iter().step_by(2).zip(["130", "140"]) {
        assert!(order.reduce_only);
        assert_eq!(order.side, Side::Sell);
        assert_eq!(order.size, Decimal::ONE);
        let OrderKind::Limit(limit) = &order.kind else {
            panic!("expected a limit")
        };
        assert_eq!(limit.time_in_force, TimeInForce::Gtc);
        assert_eq!(limit.price, number(price));
    }
    assert_eq!(run.venue.position("ETH"), number("2"));
}

#[test]
fn a_short_assigns_the_line_to_the_lower_cell_and_rounds_the_sell_limit_up() {
    for (mark, count, limit) in [("130", 2, "129.35"), ("130.001", 3, "129.36")] {
        let mut run = start_with(&short(), mark);
        assert_eq!(run.venue.position("ETH"), -Decimal::from(count));
        let mut exits = Vec::new();
        let mut resting = Vec::new();
        let mut inventory = 0;
        for (_, order) in run.venue.arrived() {
            let OrderKind::Limit(order_limit) = &order.kind else {
                panic!("expected a limit")
            };
            assert_eq!(order.size, Decimal::ONE);
            if order.reduce_only {
                assert_eq!(order.side, Side::Buy);
                assert_eq!(order_limit.time_in_force, TimeInForce::Gtc);
                exits.push(order_limit.price);
            } else {
                assert_eq!(order.side, Side::Sell);
                assert_eq!(
                    order.attached_stop.as_ref().unwrap().trigger_price,
                    number("150")
                );
                if order_limit.time_in_force == TimeInForce::Ioc {
                    inventory += 1;
                    assert_eq!(order_limit.price, number(limit));
                } else {
                    assert_eq!(order_limit.time_in_force, TimeInForce::Gtc);
                    resting.push(order_limit.price);
                }
            }
        }
        assert_eq!(inventory, count);
        assert_eq!(exits, [100, 110, 120].map(Decimal::from)[..count]);
        assert_eq!(resting, [120, 130, 140].map(Decimal::from)[count - 1..]);
        candle(&mut run, "109");
        assert_eq!(view(&run)["completed_rounds"], count - 1);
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
    let mut run = start("140");
    run.venue.limit_next_fill_to(number("0.4"));
    candle(&mut run, "129");
    assert_eq!(run.venue.position("ETH"), number("0.4"));
    assert_eq!(run.venue.arrived().len(), 4);
    candle(&mut run, "129");
    let [.., (_, entry), (_, exit)] = run.venue.arrived() else {
        panic!("expected one exit")
    };
    assert_eq!(exit.size, entry.size);
    assert_eq!(exit.side, Side::Sell);
    assert!(exit.reduce_only);
    assert!(exit.attached_stop.is_none());
    let OrderKind::Limit(limit) = &exit.kind else {
        panic!("expected a limit")
    };
    assert_eq!(limit.price, number("140"));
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
    let mut run = start_with(&two_cells(), "120");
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
            {"state":"opening","round":2}, {"state":"closing","round":1}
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
    let mut run = start("140");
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
                    open: number("140"),
                    high: number("142"),
                    low: number("129"),
                    close: number("142"),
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
            (number("130"), Liquidity::Maker, number("0.0325")),
            (number("142"), Liquidity::Taker, number("0.0781")),
        ]
    );
    assert_eq!(view(&run)["grid_profit"], "11.8894");
    assert_eq!(view(&run)["completed_rounds"], 1);
    assert_eq!(
        run.venue.open_orders().count(),
        8,
        "{:?}",
        run.engine.store().log("grid", 4)
    );
}

#[test]
fn a_partial_exit_does_not_book_a_round_or_replace_its_stop() {
    let mut run = start("140");
    candle(&mut run, "129");
    run.venue.limit_next_fill_to(number("0.4"));
    candle(&mut run, "141");
    assert_eq!(view(&run)["grid_profit"], "0");
    assert_eq!(view(&run)["completed_rounds"], 0);
    assert_eq!(run.venue.open_orders().count(), 8);
    assert_eq!(run.venue.position("ETH"), number("0.6"));
    candle(&mut run, "141");
    assert_eq!(view(&run)["grid_profit"], "9.9325");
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
    let mut run = start("140");
    candle(&mut run, "129");
    let _ = run
        .engine
        .pause(
            "grid",
            run.now(),
            keeper_engine::PauseReason::Requested,
            "pause",
        )
        .unwrap();
    let steps = candle(&mut run, "141");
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
fn a_start_outside_the_grid_either_rests_every_entry_or_ends_before_leverage() {
    for (p, safe, unsafe_mark) in [(params(), "141", "99"), (short(), "99", "141")] {
        let run = start_with(&p, safe);
        assert_eq!(run.venue.position("ETH"), Decimal::ZERO);
        assert_eq!(run.venue.arrived().len(), 4);
        assert_eq!(run.venue.open_orders().count(), 8);
        assert!(run.venue.arrived().iter().all(|(_, order)| !order.reduce_only
            && order.attached_stop.is_some()
            && matches!(&order.kind, OrderKind::Limit(limit) if limit.time_in_force == TimeInForce::Gtc)));

        let mut engine = Engine::open(Store::in_memory().unwrap()).unwrap();
        let steps = deploy(&mut engine, &p, market(unsafe_mark)).unwrap();
        assert_eq!(
            engine.deployment("grid").unwrap().status(),
            keeper_engine::Status::Ended
        );
        assert!(engine.next_request(START).unwrap().is_none());
        assert!(steps.iter().any(|step| matches!(&step.outcome,
            keeper_engine::Outcome::Controlled {intents, ..}
            if matches!(intents.as_slice(), [keeper_events::Intent::Notify(_)]))));
    }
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
    let mut run = start("140");
    run.venue.limit_next_fill_to(number("0.4"));
    candle(&mut run, "129");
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
    assert_eq!(run.venue.arrived().len(), 4);
    assert_eq!(view(&run)["cells"][3]["state"], "idle");
    assert_eq!(view(&run)["completed_rounds"], 0);
    assert_eq!(view(&run)["grid_profit"], "0");
}

#[test]
fn only_a_definitely_lost_request_gets_a_new_attempt() {
    use keeper_engine::simulation::Fault;
    let mut run = start("140");
    run.venue
        .inject([Some(Fault::RequestLost), Some(Fault::AnswerLost)]);
    candle(&mut run, "129");
    assert_eq!(run.venue.arrived()[4].1.key.to_string(), "3-1-close-2");
    assert_eq!(run.venue.position("ETH"), Decimal::ONE);
    candle(&mut run, "141");
    assert_eq!(view(&run)["grid_profit"], "9.9325");
    assert_eq!(run.venue.arrived().len(), 6);
    assert_eq!(run.engine.unresolved().unwrap(), []);
}

#[test]
fn a_lost_initial_ioc_can_retry_twice_at_the_original_limit_and_then_pauses() {
    use keeper_engine::simulation::Fault;
    for lost in [2, 3] {
        let mut engine = Engine::open(Store::in_memory().unwrap()).unwrap();
        deploy(&mut engine, &short(), market("115")).unwrap();
        let mut venue = venue("115");
        venue.inject(
            [None, Some(Fault::RequestLost), None, None, None]
                .into_iter()
                .chain(std::iter::repeat_n(Some(Fault::RequestLost), lost - 1)),
        );
        let mut run = Simulation::new(engine, venue, START);
        run.exchange().unwrap();
        if lost == 2 {
            assert_eq!(run.venue.arrived().len(), 5);
            let order = &run.venue.arrived()[3].1;
            assert_eq!(order.key.to_string(), "0-1-open-3");
            assert_eq!(
                order.attached_stop.as_ref().unwrap().key.to_string(),
                "0-1-stop-3"
            );
            assert!(
                matches!(&order.kind, OrderKind::Limit(limit) if limit.price == number("114.43"))
            );
            assert_eq!(run.venue.position("ETH"), -Decimal::ONE);
            assert_eq!(
                run.engine.deployment("grid").unwrap().status(),
                keeper_engine::Status::Running
            );
        } else {
            assert_eq!(
                run.engine.deployment("grid").unwrap().status(),
                keeper_engine::Status::Paused
            );
            assert_eq!(run.venue.arrived().len(), 3);
            assert_eq!(run.venue.sent().len(), 10);
            assert_eq!(run.venue.position("ETH"), Decimal::ZERO);
        }
    }
}

#[test]
fn repeated_lost_requests_pause_instead_of_looping() {
    let mut run = start("140");
    run.venue.inject(std::iter::repeat_n(
        Some(keeper_engine::simulation::Fault::RequestLost),
        3,
    ));
    candle(&mut run, "129");
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        keeper_engine::Status::Paused
    );
    assert_eq!(run.venue.sent().len(), 11);
    assert_eq!(run.venue.arrived().len(), 4);
}

/// Drop the engine at a single boundary, leaving the venue running. On reconnect
/// the venue resends all reports, including those already in the event log.
fn replay_with_restart(cut: usize, scenario: &str) -> usize {
    use keeper_events::EventPayload;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("keeper.db");
    let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
    let (params, mark, prices, profit, rounds, orders) = match scenario {
        "resting" => (
            two_cells(),
            "120",
            ["99", "111", "99", "121"],
            "29.8375",
            3,
            8,
        ),
        "long" => (
            params(),
            "125",
            ["125", "125", "125", "141"],
            "14.89625",
            1,
            7,
        ),
        "short" => (
            short(),
            "115",
            ["115", "115", "115", "99"],
            "14.91175",
            1,
            7,
        ),
        "short-gap" => (
            short(),
            "115",
            ["141", "99", "141", "99"],
            "84.48425",
            8,
            20,
        ),
        _ => unreachable!(),
    };
    let mut venue = venue(mark);
    if matches!(scenario, "long" | "short") {
        venue.limit_next_fill_to(number("0.4"));
    }
    deploy(&mut engine, &params, market(mark)).unwrap();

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
    for price in std::iter::once(None).chain(prices.map(Some)) {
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
                checkpoint(&mut engine, &mut venue);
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
    if scenario == "short-gap" {
        let first = &venue
            .arrived()
            .iter()
            .find(|(_, order)| order.key.as_str().starts_with("0-1-open-"))
            .unwrap()
            .1;
        assert!(matches!(&first.kind, OrderKind::Limit(limit)
            if limit.price == number("114.43") && limit.time_in_force == TimeInForce::Ioc));
        assert_eq!(
            first.attached_stop.as_ref().unwrap().trigger_price,
            number("150")
        );
    }
    let deployment = engine.deployment("grid").unwrap();
    deployment.verify(engine.store()).unwrap();
    assert_eq!(
        deployment.status(),
        keeper_engine::Status::Running,
        "cut {cut}"
    );
    let view: Value = serde_json::from_str(deployment.view().unwrap()).unwrap();
    assert_eq!(view["grid_profit"], profit, "cut {cut}");
    assert_eq!(view["completed_rounds"], rounds, "cut {cut}");
    assert_eq!(venue.position("ETH"), Decimal::ZERO, "cut {cut}");
    assert_eq!(
        venue.open_orders().count(),
        2 * params["grids"].as_u64().unwrap() as usize,
        "cut {cut}"
    );
    assert_eq!(venue.arrived().len(), orders, "cut {cut}");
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
    for scenario in ["resting", "long", "short", "short-gap"] {
        let boundaries = replay_with_restart(0, scenario);
        assert!(boundaries > 40);
        for cut in 1..=boundaries {
            replay_with_restart(cut, scenario);
        }
    }
}

#[test]
fn a_short_that_outgrows_its_allocation_pauses_without_a_new_entry() {
    let mut run = start_with(&short(), "125");
    let mut seed = 817_u64;
    for _ in 0..80 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        candle(&mut run, &(95 + (seed >> 32) % 52).to_string());
        if run.engine.deployment("grid").unwrap().status() == keeper_engine::Status::Paused {
            break;
        }
    }
    let ledger = run.engine.ledger("grid").unwrap();
    assert!(
        ledger
            .pause()
            .unwrap()
            .causes
            .iter()
            .any(|cause| cause.message.contains("allocation-exceeded"))
    );
    assert!(run.venue.open_orders().all(|order| order.reduce_only));
    assert!(run.venue.position("ETH").abs() <= Decimal::from(4));
}

#[test]
fn random_paths_bound_exposure_and_only_credit_complete_rounds() {
    use keeper_events::EventPayload;
    use std::collections::BTreeMap;
    for (p, mark) in [(params(), "140"), (params(), "115"), (short(), "125")] {
        let opening = if p["direction"] == "long" {
            Side::Buy
        } else {
            Side::Sell
        };
        for mut seed in [91_u64, 173, 817] {
            let (mut run, mut steps) = start_with_steps(&p, mark);
            let mut cash = BTreeMap::new();
            let mut profit = Decimal::ZERO;
            let mut rounds = 0;
            for _ in 0..80 {
                // Repeatable prices above the stop, including gaps across several lines.
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                // A short position may reserve more than its budget above the upper bound.
                let span = if opening == Side::Sell { 46 } else { 52 };
                let price = (95 + (seed >> 32) % span).to_string();
                steps.extend(candle(&mut run, &price));
                for step in steps.drain(..) {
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
                        let flow = if fill.side == Side::Buy {
                            -value
                        } else {
                            value
                        } - fill.fee;
                        if fill.side == opening {
                            assert!(cash.insert(round, flow).is_none());
                        } else {
                            profit += cash.remove(&round).unwrap() + flow;
                            rounds += 1;
                        }
                    }
                }
                assert_eq!(
                    run.engine.deployment("grid").unwrap().status(),
                    keeper_engine::Status::Running,
                    "{} price {price} {:?}",
                    p["direction"],
                    run.engine.ledger("grid").unwrap().pause()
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
                let ledger = run.engine.ledger("grid").unwrap();
                for order in ledger.open_orders().filter(|order| {
                    order.terms.reduce_only && matches!(order.terms.kind, OrderKind::Limit(_))
                }) {
                    let (cell, _) = order.terms.key.as_str().split_once("-close-").unwrap();
                    assert!(ledger.open_orders().any(|stop| {
                        stop.terms
                            .key
                            .as_str()
                            .starts_with(&format!("{cell}-stop-"))
                            && !stop.waiting_for_parent()
                    }));
                }
                assert_eq!(legs, [1; 4]);
                assert_eq!(stops, [1; 4]);
                assert!(run.venue.open_orders().count() <= 2 * 4 + 2);
                assert!(exits <= run.venue.position("ETH").abs());
                assert!(run.venue.position("ETH").abs() <= Decimal::from(4));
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
}

#[test]
fn a_hundred_cells_fit_in_one_live_evaluation_and_the_device_view() {
    let mut engine = Engine::open(Store::in_memory().unwrap()).unwrap();
    let mut p = params();
    p["grids"] = json!(100);
    p["investment"] = json!("7035");
    deploy(&mut engine, &p, market("100")).unwrap();
    let mut run = Simulation::new(engine, venue("100"), START);
    run.exchange().unwrap();
    assert_eq!(run.venue.arrived().len(), 199);
    assert_eq!(run.venue.position("ETH"), Decimal::from(99));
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

fn partial_inventory() -> Simulation {
    partial_inventory_with(Engine::open(Store::in_memory().unwrap()).unwrap())
}

fn partial_inventory_with(mut engine: Engine) -> Simulation {
    deploy(&mut engine, &params(), market("125")).unwrap();
    let mut venue = venue("125");
    venue.limit_next_fill_to(number("0.4"));
    let mut run = Simulation::new(engine, venue, START);
    run.exchange().unwrap();
    run
}

#[test]
fn the_fifth_ioc_waits_for_its_last_fill_or_a_confirmed_shortfall() {
    use keeper_engine::{Outcome, Status, Write};
    use keeper_events::{EventPayload, Intent, OrderStatus};

    for complete in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("keeper.db");
        let mut run = partial_inventory_with(Engine::open(Store::open(&db).unwrap()).unwrap());
        run.venue.limit_next_fill_to(number("0.2"));
        candle(&mut run, "125");
        for _ in 0..3 {
            run.venue.limit_next_fill_to(number("0.1"));
            candle(&mut run, "125");
        }
        assert_eq!(run.venue.position("ETH"), number("0.9"));
        let next = flat(run.now(), "125");
        let mut now = next.close_time;
        let mut engine = run.engine;
        let mut venue = run.venue;
        engine
            .handle("grid", now, EventPayload::CandleClosed(next))
            .unwrap();
        let request = engine.next_request(now).unwrap().unwrap();
        assert!(matches!(&request.write, Write::Place(order) if order.size == number("0.1")));
        if !complete {
            venue.limit_next_fill_to(number("0.04"));
        }
        let answer = venue.send(&request, now);
        engine.bind_order(now, request.id, 101).unwrap();
        engine.answered(now, request.id, answer).unwrap();
        let EventPayload::OrderUpdate(mut update) = venue.next_report().unwrap().payload else {
            panic!("expected the IOC terminal report")
        };
        assert_eq!(update.status, OrderStatus::Filled);
        // The live terminal report can say zero even for a partial IOC.
        update.remaining_size = Decimal::ZERO;
        let terminal = EventPayload::OrderUpdate(update.clone());
        let fill = venue.next_report().unwrap().payload;
        assert!(matches!(&fill, EventPayload::Fill(report) if report.order == update.order));
        engine.handle("grid", now, terminal.clone()).unwrap();
        drop(engine);
        let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
        engine.load("grid", GRID.clone()).unwrap();
        engine.handle("grid", now, terminal.clone()).unwrap();
        let next = flat(now, "126");
        now = next.close_time;
        let steps = engine
            .handle("grid", now, EventPayload::CandleClosed(next))
            .unwrap();
        assert!(
            steps
                .iter()
                .any(|step| matches!(&step.event.payload, EventPayload::CandleClosed(_)))
        );
        assert_eq!(engine.deployment("grid").unwrap().status(), Status::Running);
        assert!(engine.next_request(now).unwrap().is_none());

        let mut steps = engine.handle("grid", now, fill.clone()).unwrap();
        assert_eq!(engine.deployment("grid").unwrap().status(), Status::Running);
        if !complete {
            engine
                .confirm_remainders("grid", now, std::slice::from_ref(&update.order))
                .unwrap();
            assert_eq!(engine.deployment("grid").unwrap().status(), Status::Paused);
        }
        steps.extend(engine.handle("grid", now, terminal.clone()).unwrap());
        steps.extend(engine.handle("grid", now, fill).unwrap());
        assert_eq!(
            steps
                .iter()
                .filter(|step| step.event.payload == terminal)
                .count(),
            1
        );
        assert_eq!(engine.ledger("grid").unwrap().fills, 6);
        if complete {
            assert_eq!(engine.deployment("grid").unwrap().status(), Status::Running);
            let exit = engine.next_request(now).unwrap().unwrap();
            assert!(
                matches!(exit.write, Write::Place(order) if order.reduce_only && order.size == Decimal::ONE)
            );
        } else {
            assert_eq!(engine.deployment("grid").unwrap().status(), Status::Paused);
            assert!(steps.iter().any(|step| matches!(&step.outcome, Outcome::Controlled { intents, .. }
                if matches!(intents.as_slice(), [Intent::Notify(note)] if note.body.contains("0.06") && note.body.contains("5")))));
        }
        // Pausing withdraws the other cells' resting entries.
        while let Some(request) = engine.next_request(now).unwrap() {
            assert!(!complete && matches!(request.write, Write::Cancel { .. }));
        }
    }
}

#[test]
fn a_partial_ioc_protects_the_whole_cell_and_only_buys_the_gap_at_the_next_close() {
    let mut run = partial_inventory();
    let entry = &run.venue.arrived()[3].1;
    let stop = entry.attached_stop.as_ref().unwrap().key.clone();
    assert_eq!(run.venue.position("ETH"), number("0.4"));
    assert_eq!(run.venue.arrived().len(), 4);
    assert!(
        run.engine
            .ledger("grid")
            .unwrap()
            .open_orders()
            .any(|order| order.terms.key == stop
                && !order.waiting_for_parent()
                && order.terms.size == Decimal::ONE)
    );
    candle(&mut run, "126");
    let [_, _, _, _, (_, gap), (_, exit)] = run.venue.arrived() else {
        panic!("missing gap or exit")
    };
    assert_eq!(gap.size, number("0.6"));
    assert!(gap.attached_stop.is_none());
    assert!(matches!(&gap.kind, OrderKind::Limit(limit)
        if limit.price == number("126.63") && limit.time_in_force == TimeInForce::Ioc));
    assert_eq!(exit.size, Decimal::ONE);
    assert!(exit.reduce_only);
    assert_eq!(run.venue.position("ETH"), Decimal::ONE);
    candle(&mut run, "141");
    assert_eq!(view(&run)["grid_profit"], "14.29592");
    assert!(!run.venue.open_orders().any(|order| order.key == stop));
}

#[test]
fn the_fifth_gap_order_either_completes_the_cell_or_pauses_with_a_notice() {
    use keeper_engine::{Outcome, Status};
    use keeper_events::Intent;
    for complete in [false, true] {
        let mut run = partial_inventory();
        for i in 1..=5 {
            if i < 5 || !complete {
                run.venue.limit_next_fill_to(number("0.1"));
            }
            let steps = candle(&mut run, "125");
            let status = run.engine.deployment("grid").unwrap().status();
            if i < 5 {
                assert_eq!(status, Status::Running);
                assert_eq!(run.venue.arrived().len(), 4 + i);
                continue;
            }
            if complete {
                assert_eq!(status, Status::Running);
                assert_eq!(run.venue.position("ETH"), Decimal::ONE);
                assert_eq!(run.venue.arrived().len(), 10);
                assert!(run.venue.arrived()[9].1.reduce_only);
            } else {
                assert_eq!(status, Status::Paused);
                assert_eq!(run.venue.position("ETH"), number("0.9"));
                assert_eq!(run.venue.arrived().len(), 9);
                assert!(steps.iter().any(|step| matches!(&step.outcome, Outcome::Controlled { intents, .. }
                    if matches!(intents.as_slice(), [Intent::Notify(note)] if note.body.contains("0.1") && note.body.contains("5")))));
                let ledger = run.engine.ledger("grid").unwrap();
                assert!(
                    ledger
                        .pause()
                        .unwrap()
                        .causes
                        .iter()
                        .any(|cause| cause.message.contains("0.1") && cause.message.contains("5"))
                );
                assert!(
                    ledger
                        .open_orders()
                        .any(|order| order.terms.key.to_string() == "3-1-stop-1"
                            && !order.waiting_for_parent())
                );
                candle(&mut run, "125");
                assert_eq!(run.venue.arrived().len(), 9);
            }
        }
    }
}

#[test]
fn an_unconfirmed_ioc_cannot_be_topped_up_across_a_restart_or_a_late_fill() {
    use keeper_events::{CandleInterval, EventPayload, OrderStatus};
    for live in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("keeper.db");
        let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
        deploy(&mut engine, &params(), market("125")).unwrap();
        let mut venue = venue("125");
        venue.limit_next_fill_to(number("0.4"));
        while let Some(request) = engine.next_request(START).unwrap() {
            let answer = venue.send(&request, START);
            if live && request.attached_cloid.is_some() {
                engine
                    .bind_order(START, request.id, 100 + venue.arrived().len() as u64)
                    .unwrap();
            }
            engine.answered(START, request.id, answer).unwrap();
        }
        let mut last_fill = None;
        while let Some(report) = venue.next_report() {
            match report.payload {
                EventPayload::OrderUpdate(mut update)
                    if live && update.status == OrderStatus::Filled =>
                {
                    update.remaining_size = Decimal::ZERO;
                    engine
                        .handle("grid", START, EventPayload::OrderUpdate(update))
                        .unwrap();
                }
                EventPayload::Fill(mut fill) => {
                    fill.size = number("0.2");
                    engine
                        .handle("grid", START, EventPayload::Fill(fill.clone()))
                        .unwrap();
                    fill.trade_id += 1;
                    last_fill = Some(fill);
                }
                payload => {
                    engine.handle("grid", START, payload).unwrap();
                }
            }
        }
        drop(engine);
        let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
        engine.load("grid", GRID.clone()).unwrap();
        let mut now = START;
        let mut unwanted = flat(now, "126");
        unwanted.interval = CandleInterval::M5;
        assert!(matches!(
            engine.handle(
                "grid",
                unwanted.close_time,
                EventPayload::CandleClosed(unwanted)
            ),
            Err(keeper_engine::Error::Unexpected(_))
        ));
        // Wait past the old eight-bit attempt counter, including a restart
        // between the first close and the missing fill.
        for minute in 1..=if live { 260 } else { 1 } {
            let price = if minute == 1 { "126" } else { "127" };
            let candle = flat(now, price);
            now = candle.close_time;
            let steps = engine
                .handle("grid", now, EventPayload::CandleClosed(candle))
                .unwrap();
            assert!(steps.iter().any(|step| matches!(&step.event.payload,
                EventPayload::CandleClosed(candle) if candle.close_time == now)));
            assert!(steps.iter().all(|step| matches!(&step.outcome,
                keeper_engine::Outcome::Evaluated(intents) if intents.is_empty())));
            assert_eq!(
                engine.ledger("grid").unwrap().markets()["ETH"].price,
                Some(number(price))
            );
            assert!(engine.next_request(now).unwrap().is_none());
            if minute == 1 {
                drop(engine);
                engine = Engine::open(Store::open(&db).unwrap()).unwrap();
                engine.load("grid", GRID.clone()).unwrap();
                engine
                    .handle("grid", now, EventPayload::Fill(last_fill.take().unwrap()))
                    .unwrap();
            }
        }
        let keys = engine
            .ledger("grid")
            .unwrap()
            .awaiting_comparison()
            .cloned()
            .collect::<Vec<_>>();
        assert_eq!(keys.len(), usize::from(live));
        engine.confirm_remainders("grid", now, &keys).unwrap();
        let repeated = flat(now - 60_000, if live { "127" } else { "126" });
        engine
            .handle("grid", now, EventPayload::CandleClosed(repeated))
            .unwrap();
        assert!(engine.next_request(now).unwrap().is_none());
        let candle = flat(now, "128");
        now = candle.close_time;
        engine
            .handle("grid", now, EventPayload::CandleClosed(candle))
            .unwrap();
        let request = engine.next_request(now).unwrap().unwrap();
        let keeper_engine::Write::Place(gap) = request.write else {
            panic!("expected an order")
        };
        assert_eq!(gap.key.to_string(), "3-1-open-2");
        assert_eq!(gap.size, number("0.6"));
        assert!(gap.attached_stop.is_none());
        assert!(matches!(gap.kind, OrderKind::Limit(limit) if limit.price == number("128.64")));
        assert!(engine.next_request(now).unwrap().is_none());
    }
}

#[test]
fn an_unfilled_ioc_retries_with_a_new_protective_stop() {
    let mut engine = Engine::open(Store::in_memory().unwrap()).unwrap();
    deploy(&mut engine, &params(), market("125")).unwrap();
    let mut venue = venue("125");
    venue.candle(&flat(START - 60_000, "127"));
    let mut run = Simulation::new(engine, venue, START);
    run.exchange().unwrap();
    assert_eq!(run.venue.position("ETH"), Decimal::ZERO);
    assert_eq!(run.venue.open_orders().count(), 6);
    assert_eq!(run.venue.arrived().len(), 4);
    candle(&mut run, "126");
    assert_eq!(run.venue.position("ETH"), Decimal::ONE);
    let retry = &run.venue.arrived()[4].1;
    assert_eq!(retry.size, Decimal::ONE);
    assert_eq!(
        retry.attached_stop.as_ref().unwrap().key.to_string(),
        "3-1-stop-2"
    );
    assert_eq!(run.venue.open_orders().count(), 8);
}
