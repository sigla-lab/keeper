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
    let short = params["direction"] == "short";
    let params = params.to_string();
    let envelope = Envelope {
        strategy: StrategyVersion::of(&GRID),
        markets: vec!["ETH".into()],
        allocated_usdc,
        max_leverage: 2,
        max_open_orders,
        max_drawdown_percent: number(match (short, max_open_orders) {
            (true, 10) => "40.876785714286",
            (false, 10) => "40.647832267235",
            _ => "50",
        }),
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
    let orders: Vec<_> = run
        .venue
        .arrived()
        .iter()
        .filter(|(_, o)| matches!(o.kind, OrderKind::Limit(_)))
        .collect();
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
            if matches!(order.kind, OrderKind::Trigger(_)) {
                continue;
            }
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
    assert_eq!(run.venue.arrived().len(), 5);
    candle(&mut run, "129");
    let [.., (_, entry), (_, _), (_, exit)] = run.venue.arrived() else {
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
        .filter(|(_, order)| matches!(order.kind, OrderKind::Limit(_)))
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
    assert_eq!(run.venue.open_orders().count(), 9);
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
    assert_eq!(run.venue.open_orders().count(), 1);
    assert_eq!(run.venue.arrived().len(), 5);
    assert_eq!(view(&run)["cells"][3]["state"], "idle");
    assert_eq!(view(&run)["completed_rounds"], 0);
    assert_eq!(view(&run)["grid_profit"], "0");
}

#[test]
fn only_a_definitely_lost_request_gets_a_new_attempt() {
    use keeper_engine::simulation::Fault;
    let mut run = start("140");
    run.venue
        .inject([None, Some(Fault::RequestLost), Some(Fault::AnswerLost)]);
    candle(&mut run, "129");
    assert_eq!(run.venue.arrived()[5].1.key.to_string(), "3-1-close-2");
    assert_eq!(run.venue.position("ETH"), Decimal::ONE);
    candle(&mut run, "141");
    assert_eq!(view(&run)["grid_profit"], "9.9325");
    assert_eq!(run.venue.arrived().len(), 7);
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
            assert_eq!(run.venue.arrived().len(), 6);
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
    run.venue
        .inject(std::iter::once(None).chain(std::iter::repeat_n(
            Some(keeper_engine::simulation::Fault::RequestLost),
            3,
        )));
    candle(&mut run, "129");
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        keeper_engine::Status::Paused
    );
    assert_eq!(run.venue.sent().len(), 12);
    assert_eq!(run.venue.arrived().len(), 5);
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
            // Keep the mark inside the recovery range while trades can gap
            // through all the limits. A loss-side mark deliberately ends a grid.
            if scenario == "resting" && price == "99" {
                venue.mark("ETH", number("100"), now);
            }
            if scenario == "short-gap" && price == "141" {
                venue.mark("ETH", number("140"), now);
            }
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
                if engine.recovering("grid") {
                    venue.reconcile(&mut engine, "grid", now).unwrap();
                    assert!(!engine.recovering("grid"), "cut {cut}");
                    continue;
                }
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
        "{scenario} cut {cut}: {:?} {:?}",
        engine.ledger("grid").unwrap().pause(),
        venue.arrived()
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
    assert_eq!(
        venue
            .arrived()
            .iter()
            .filter(|(_, order)| matches!(order.kind, OrderKind::Limit(_)))
            .count(),
        orders,
        "cut {cut}"
    );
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
            let (dir, mut run) = on_disk(&p, mark);
            let mut cursor = 0;
            let mut cash = BTreeMap::new();
            let mut profit = Decimal::ZERO;
            let mut rounds = 0;
            for _ in 0..80 {
                // Repeatable prices above the stop, including gaps across several lines.
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                // A short position may reserve more than its budget above the upper bound.
                let span = if opening == Side::Sell { 46 } else { 52 };
                let price = (95 + (seed >> 32) % span).to_string();
                candle(&mut run, &price);
                // The venue may move through a boundary between two restarts.
                // Only recover on the safe side, where the grid can continue.
                let safe = if opening == Side::Buy {
                    number(&price) >= number("100")
                } else {
                    number(&price) <= number("140")
                };
                if safe && seed % 7 == 0 {
                    pause_grid(&mut run);
                    run = restart(run, &dir);
                    assert_eq!(
                        run.engine.deployment("grid").unwrap().status(),
                        keeper_engine::Status::Paused
                    );
                    assert!(run.venue.open_orders().all(|o| o.reduce_only));
                    resume_grid(&mut run, &price);
                }
                if safe && seed % 11 == 0 {
                    run = restart(run, &dir);
                }
                for step in run.engine.store().log("grid", cursor).unwrap() {
                    cursor = step.event.seq;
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
                assert_eq!(
                    backstops(&run).len(),
                    usize::from(!run.venue.position("ETH").is_zero())
                );
                for order in run.venue.open_orders() {
                    if matches!(&order.kind, OrderKind::Trigger(t) if t.position_level) {
                        continue;
                    }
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
                assert!(!ledger.drawdown_reached());
                assert_eq!(run.engine.open_writes("grid").unwrap(), Default::default());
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
            assert_eq!(
                run.venue
                    .sent()
                    .iter()
                    .collect::<std::collections::BTreeSet<_>>()
                    .len(),
                run.venue.sent().len()
            );
            run.engine
                .deployment("grid")
                .unwrap()
                .verify(run.engine.store())
                .unwrap();
            // At full inventory, a mark crossing the stop must hand control
            // to settlement before the drawdown limit interrupts the grid.
            candle(&mut run, if opening == Side::Buy { "91" } else { "149" });
            assert_eq!(run.venue.position("ETH").abs(), Decimal::from(4));
            assert!(!run.engine.ledger("grid").unwrap().drawdown_reached());
            let mark = if opening == Side::Buy { "90" } else { "150" };
            run.venue.mark("ETH", number(mark), run.now() + 1);
            let steps = run.exchange().unwrap();
            assert_eq!(notices(&steps).len(), 1);
            assert_ended(&run);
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
    assert_eq!(run.venue.arrived().len(), 200);
    assert_eq!(run.venue.position("ETH"), Decimal::from(99));
    assert_eq!(run.venue.open_orders().count(), 201);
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
            venue.reconcile(&mut engine, "grid", now).unwrap();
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
    assert_eq!(run.venue.arrived().len(), 5);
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
    let [_, _, _, _, _, (_, gap), (_, exit)] = run.venue.arrived() else {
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
                assert_eq!(run.venue.arrived().len(), 5 + i);
                continue;
            }
            if complete {
                assert_eq!(status, Status::Running);
                assert_eq!(run.venue.position("ETH"), Decimal::ONE);
                assert_eq!(run.venue.arrived().len(), 11);
                assert!(run.venue.arrived()[10].1.reduce_only);
            } else {
                assert_eq!(status, Status::Paused);
                assert_eq!(run.venue.position("ETH"), number("0.9"));
                assert_eq!(run.venue.arrived().len(), 10);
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
                assert_eq!(run.venue.arrived().len(), 10);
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
        let request = engine.next_request(START).unwrap().unwrap();
        assert!(
            matches!(&request.write, keeper_engine::Write::Place(order) if matches!(&order.kind,OrderKind::Trigger(t) if t.position_level))
        );
        let answer = venue.send(&request, START);
        engine.answered(START, request.id, answer).unwrap();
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
        venue.reconcile(&mut engine, "grid", now).unwrap();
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
    assert_eq!(run.venue.open_orders().count(), 9);
}

fn backstops(run: &Simulation) -> Vec<&keeper_events::PlaceOrder> {
    run.venue
        .open_orders()
        .filter(
            |order| matches!(&order.kind, OrderKind::Trigger(trigger) if trigger.position_level),
        )
        .collect()
}

#[test]
fn a_partial_entry_has_a_position_stop_even_after_pause_cancels_its_parent() {
    for (p, start_price, touch, stop, side) in [
        (params(), "140", "129", "90", Side::Sell),
        (short(), "100", "111", "150", Side::Buy),
    ] {
        let mut run = start_with(&p, start_price);
        run.venue.limit_next_fill_to(number("0.04"));
        candle(&mut run, touch);
        let [backstop] = backstops(&run)
            .try_into()
            .unwrap_or_else(|_| panic!("one backstop expected"));
        assert_eq!(backstop.side, side);
        assert!(backstop.reduce_only);
        assert_eq!(backstop.size, Decimal::ZERO);
        assert!(
            matches!(&backstop.kind, OrderKind::Trigger(t) if t.trigger_price == number(stop) && t.limit_price.is_none())
        );
        let key = backstop.key.clone();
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
        assert_eq!(run.venue.open_orders().count(), 1);
        assert_eq!(backstops(&run)[0].key, key);
    }
}

#[test]
fn a_new_position_gets_a_fresh_backstop_after_flattening() {
    let mut run = start("140");
    candle(&mut run, "129");
    let first = backstops(&run)[0].key.clone();
    candle(&mut run, "141");
    assert!(backstops(&run).is_empty());
    candle(&mut run, "129");
    assert_eq!(backstops(&run).len(), 1);
    assert_ne!(backstops(&run)[0].key, first);
}

fn notices(steps: &[keeper_engine::Step]) -> Vec<&str> {
    use keeper_engine::Outcome;
    use keeper_events::Intent;
    steps
        .iter()
        .flat_map(|step| match &step.outcome {
            Outcome::Evaluated(intents) | Outcome::Controlled { intents, .. } => intents.as_slice(),
            _ => &[],
        })
        .filter_map(|intent| match intent {
            Intent::Notify(note) => Some(note.body.as_str()),
            _ => None,
        })
        .collect()
}

fn assert_ended(run: &Simulation) {
    let ledger = run.engine.ledger("grid").unwrap();
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        keeper_engine::Status::Ended
    );
    assert_eq!(run.venue.position("ETH"), Decimal::ZERO);
    assert_eq!(ledger.markets()["ETH"].holding.size, Decimal::ZERO);
    assert_eq!(run.venue.open_orders().count(), 0);
    assert_eq!(ledger.open_orders().count(), 0);
    let receipt = ledger.end_receipt().unwrap();
    assert!(
        receipt.close && receipt.error.is_none() && receipt.remaining.as_ref().unwrap().is_empty()
    );
    run.engine
        .deployment("grid")
        .unwrap()
        .verify(run.engine.store())
        .unwrap();
}

#[test]
fn a_triggered_stop_finishes_the_grid_and_closes_the_remnant_once() {
    for (p, start_price, entry, stop) in [
        (params(), "140", "129", "90"),
        (short(), "100", "111", "150"),
    ] {
        let mut run = start_with(&p, start_price);
        run.venue.limit_next_fill_to(number("0.4"));
        candle(&mut run, entry);
        run.venue.limit_next_fill_to(number("0.35"));
        run.venue.mark("ETH", number(stop), run.now() + 1);
        let steps = run.exchange().unwrap();
        assert_eq!(notices(&steps).len(), 1);
        assert_ended(&run);
        assert!(run.venue.arrived().iter().any(|(_, o)| o.reduce_only
            && matches!(&o.kind,OrderKind::Limit(l) if l.time_in_force == TimeInForce::Ioc)
            && o.size == number("0.05")));
        deploy_again(&mut run, &p, start_price);
    }
}

fn deploy_again(run: &mut Simulation, p: &Value, price: &str) {
    let now = run.now();
    let engine = &mut run.engine;
    let params = p.to_string();
    let envelope = engine.envelope("grid").unwrap().clone();
    engine
        .start(
            Origin::Phone,
            "next",
            now,
            GRID.clone(),
            envelope,
            &params,
            vec![market(price)],
            vec![],
        )
        .unwrap();
}

#[test]
fn an_excursion_notifies_once_until_price_returns_inside() {
    for (p, start_price, outside, inside, beyond_stop) in [
        (params(), "140", "141", "140", "89"),
        (short(), "100", "99", "100", "151"),
    ] {
        let mut run = start_with(&p, start_price);
        let orders = run.venue.sent().len();
        for (price, expected) in [(outside, 1), (outside, 0), (inside, 0), (outside, 1)] {
            assert_eq!(notices(&candle(&mut run, price)).len(), expected);
            assert_eq!(run.venue.sent().len(), orders);
        }
        let steps = candle(&mut run, beyond_stop);
        assert_eq!(notices(&steps).len(), 1);
        assert_ended(&run);
    }
}

fn cancel_external(run: &mut Simulation, key: &str) -> Vec<keeper_engine::Step> {
    let id = run
        .engine
        .ledger("grid")
        .unwrap()
        .open_orders()
        .find(|o| o.terms.key.as_str() == key)
        .unwrap()
        .cloid;
    run.venue.cancel_external(id, run.now() + 1);
    run.exchange().unwrap()
}

#[test]
fn an_entry_without_margin_does_not_leave_its_stop_behind() {
    // Hyperliquid may cancel the entry whole or after a part of it filled.
    for part in ["0", "0.4"] {
        let mut run = start("140");
        if part != "0" {
            run.venue.limit_next_fill_to(number(part));
            candle(&mut run, "129");
        }
        let filled = run.venue.position("ETH");
        let entry = order_id(&run, "3-1-open-1");
        let stop = order_id(&run, "3-1-stop-1");
        run.venue.cancel_for_margin(entry, run.now() + 1);
        let steps = run.exchange().unwrap();
        assert_eq!(status(&run), keeper_engine::Status::Paused);
        assert!(notices(&steps)[0].contains("marginCanceled"));
        let ledger = run.engine.ledger("grid").unwrap();
        assert!(ledger.open_orders().all(|order| order.cloid != stop));
        assert_eq!(run.venue.open_orders().count(), backstops(&run).len());
        assert_eq!(run.venue.position("ETH"), filled);
        // What is held keeps its position stop.
        assert_eq!(backstops(&run).is_empty(), filled.is_zero());

        resume_grid(&mut run, "140");
        assert_eq!(status(&run), keeper_engine::Status::Running);
        let stops = run.venue.open_orders();
        let stops = stops.filter(|order| matches!(order.kind, OrderKind::Trigger(_)));
        assert_eq!(
            stops.count(),
            4 + backstops(&run).len(),
            "one for each cell"
        );
    }
}

#[test]
fn a_grid_that_paused_itself_opens_nothing_after_a_round() {
    let (_dir, mut run) = on_disk(&params(), "140");
    candle(&mut run, "129");
    let entry = run
        .engine
        .ledger("grid")
        .unwrap()
        .open_orders()
        .find(|order| order.terms.key.as_str().contains("-open-"))
        .unwrap()
        .terms
        .key
        .clone();
    cancel_external(&mut run, entry.as_str());
    let status = |run: &Simulation| run.engine.deployment("grid").unwrap().status();
    assert_eq!(status(&run), keeper_engine::Status::Paused);
    let steps = candle(&mut run, "141");
    assert_eq!(run.venue.position("ETH"), Decimal::ZERO);
    assert!(notices(&steps).is_empty(), "{:?}", notices(&steps));
    let events = run.engine.store().log("grid", 0).unwrap();
    let has_reopened = events.iter().any(|entry| {
        matches!(&entry.event.payload, keeper_events::EventPayload::IntentResult(result)
            if result.key.as_str().contains("-2-open-"))
    });
    assert!(!has_reopened, "a pause lets nothing open");
}

#[test]
fn an_external_stop_cancellation_is_repaired_only_once_per_position_or_cell() {
    for position in [true, false] {
        let (dir, mut run) = on_disk(&params(), "140");
        candle(&mut run, "129");
        cancel_twice_and_try_to_resume(&mut run, position, "129");
        let mut run = restart(run, &dir);
        assert_resume_blocked(&mut run, "129", "stop");
    }
}

#[test]
fn resuming_a_repaired_partial_ioc_keeps_the_replacement_as_its_only_child() {
    let mut run = partial_inventory();
    pause_grid(&mut run);
    let steps = cancel_external(&mut run, "3-1-stop-1");
    assert_eq!(notices(&steps).len(), 1);
    let child = run
        .venue
        .open_orders()
        .find(|o| o.size == Decimal::ONE && matches!(o.kind, OrderKind::Trigger(_)))
        .unwrap()
        .key
        .clone();
    assert_ne!(child.as_str(), "3-1-stop-1");
    let before = run.venue.arrived().len();
    resume_grid(&mut run, "125");
    assert_eq!(run.venue.position("ETH"), Decimal::ONE);
    let orders = &run.venue.arrived()[before..];
    assert!(
        orders
            .iter()
            .any(|(_, o)| o.size == number("0.6") && o.attached_stop.is_none())
    );
    assert_eq!(
        run.venue
            .open_orders()
            .filter(|o| matches!(o.kind, OrderKind::Trigger(_)) && o.size == Decimal::ONE)
            .count(),
        4
    );
    assert!(run.venue.open_orders().any(|o| o.key == child));
    candle(&mut run, "141");
    assert!(!run.venue.open_orders().any(|o| o.key == child));
    assert_eq!(view(&run)["completed_rounds"], 1);
}

#[test]
fn an_active_partial_ioc_stop_is_repaired_even_while_paused() {
    for position in [true, false] {
        let mut run = partial_inventory();
        pause_grid(&mut run);
        cancel_twice_and_try_to_resume(&mut run, position, "125");
    }
}

fn cancel_twice_and_try_to_resume(run: &mut Simulation, position: bool, mark: &str) {
    let find_stop = |run: &Simulation| {
        run.engine
            .ledger("grid")
            .unwrap()
            .open_orders()
            .find(|o| {
                matches!(&o.terms.kind, OrderKind::Trigger(t) if t.position_level==position)
                    && !o.waiting_for_parent()
            })
            .unwrap()
            .terms
            .key
            .to_string()
    };
    let old = find_stop(run);
    let first = cancel_external(run, &old);
    assert_eq!(notices(&first).len(), 1);
    let replacement = find_stop(run);
    assert_ne!(replacement, old);
    let second = cancel_external(run, &replacement);
    assert_eq!(notices(&second).len(), 1);
    assert!(notices(&second)[0].contains("will not replace"));
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        keeper_engine::Status::Paused
    );
    assert_eq!(
        run.venue
            .open_orders()
            .filter(|o| matches!(&o.kind, OrderKind::Trigger(t) if t.position_level == position))
            .count(),
        0
    );
    assert_resume_blocked(run, mark, "stop");
}

fn assert_resume_blocked(run: &mut Simulation, mark: &str, reason: &str) {
    let before = run.venue.sent().len();
    let steps = resume_grid(run, mark);
    assert_eq!(run.venue.sent().len(), before);
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        keeper_engine::Status::Paused
    );
    assert!(
        notices(&steps).iter().any(|note| note.contains(reason)),
        "{steps:?}"
    );
    assert!(
        run.engine
            .ledger("grid")
            .unwrap()
            .pause()
            .unwrap()
            .causes
            .iter()
            .any(|cause| cause.message.contains(reason))
    );
    run.engine
        .deployment("grid")
        .unwrap()
        .verify(run.engine.store())
        .unwrap();
}

#[test]
fn a_refused_stop_replacement_cannot_be_silently_bypassed_on_resume() {
    use keeper_engine::{Answer, Write};
    for key in ["3-1-stop-1", "backstop-1"] {
        let mut run = partial_inventory();
        pause_grid(&mut run);
        let id = run
            .engine
            .ledger("grid")
            .unwrap()
            .open_orders()
            .find(|order| order.terms.key.as_str() == key)
            .unwrap()
            .cloid;
        let now = run.now() + 1;
        run.venue.cancel_external(id, now);
        let report = run.venue.next_report().unwrap();
        run.engine.handle("grid", now, report.payload).unwrap();
        let replacement = run.engine.next_request(now).unwrap().unwrap();
        assert!(
            matches!(&replacement.write, Write::Place(order) if order.reduce_only && matches!(order.kind, OrderKind::Trigger(_)))
        );
        run.engine
            .answered(
                now,
                replacement.id,
                Answer::Rejected {
                    code: "stop-refused".into(),
                    message: "stop was refused".into(),
                },
            )
            .unwrap();
        assert_resume_blocked(&mut run, "125", "stop");
    }
}

/// Lets the exchange lose the next request `times` times and returns the
/// requests that were lost.
fn lose(run: &mut Simulation, times: usize) -> Vec<keeper_engine::Request> {
    let now = run.now() + 1;
    (0..times)
        .map(|_| {
            let request = run.engine.next_request(now).unwrap().unwrap();
            run.engine
                .answered(now, request.id, keeper_engine::Answer::NeverArrived)
                .unwrap();
            request
        })
        .collect()
}

#[test]
fn a_lost_stop_replacement_is_sent_again_at_most_twice() {
    for lost in 1..=3 {
        let mut run = partial_inventory();
        pause_grid(&mut run);
        let id = order_id(&run, "3-1-stop-1");
        let now = run.now() + 1;
        run.venue.cancel_external(id, now);
        let report = run.venue.next_report().unwrap();
        run.engine.handle("grid", now, report.payload).unwrap();
        lose(&mut run, lost);
        run.exchange().unwrap();
        let stops = run
            .venue
            .open_orders()
            .filter(|o| matches!(o.kind, OrderKind::Trigger(_)) && o.size == Decimal::ONE)
            .count();
        if lost == 3 {
            assert_eq!(stops, 0);
            assert_resume_blocked(&mut run, "125", "stop");
        } else {
            assert_eq!(stops, 1);
            resume_grid(&mut run, "125");
            assert_eq!(run.venue.position("ETH"), Decimal::ONE);
        }
    }
}

#[test]
fn an_exit_that_is_lost_during_a_pause_is_sent_again() {
    let mut run = start("140");
    // The entry fills, and its exit is still on the way when the pause comes.
    let fall = flat(run.now(), "129");
    let now = fall.close_time;
    run.venue.candle(&fall);
    while let Some(report) = run.venue.next_report() {
        run.engine.handle("grid", now, report.payload).unwrap();
    }
    let _ = run
        .engine
        .pause("grid", now, keeper_engine::PauseReason::Requested, "test")
        .unwrap();
    let mut lost = 0;
    while let Some(request) = run.engine.next_request(now).unwrap() {
        let is_exit = matches!(&request.write, keeper_engine::Write::Place(order)
            if order.key.as_str() == "3-1-close-1");
        let answer = if is_exit {
            lost += 1;
            keeper_engine::Answer::NeverArrived
        } else {
            run.venue.send(&request, now)
        };
        run.engine.answered(now, request.id, answer).unwrap();
    }
    assert_eq!(lost, 1);
    run.exchange().unwrap();
    assert_eq!(
        run.venue
            .open_orders()
            .filter(|o| o.reduce_only && matches!(o.kind, OrderKind::Limit(_)))
            .count(),
        1
    );
    // The loop above went past the clock of the simulation.
    run.run_until(now).unwrap();
    resume_grid(&mut run, "129");
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        keeper_engine::Status::Running
    );
}

#[test]
fn a_position_stop_that_the_exchange_removed_is_back_after_a_resume() {
    let mut run = start("140");
    candle(&mut run, "129");
    let id = order_id(&run, "backstop-1");
    let now = run.now() + 1;
    run.venue.cancel_external(id, now);
    let mut report = run.venue.next_report().unwrap();
    let keeper_events::EventPayload::OrderUpdate(update) = &mut report.payload else {
        panic!("{report:?}")
    };
    update.detail = "openInterestCapCanceled".into();
    run.engine.handle("grid", now, report.payload).unwrap();
    run.exchange().unwrap();
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        keeper_engine::Status::Paused
    );
    resume_grid(&mut run, "129");
    let stops = run
        .venue
        .open_orders()
        .filter(|o| matches!(&o.kind, OrderKind::Trigger(t) if t.position_level))
        .count();
    assert_eq!(stops, 1);
}

fn status(run: &Simulation) -> keeper_engine::Status {
    run.engine.deployment("grid").unwrap().status()
}

fn entries(run: &Simulation) -> usize {
    run.venue.open_orders().filter(|o| !o.reduce_only).count()
}

/// The stops of single cells that protect something now.
fn armed_cell_stops(run: &Simulation) -> usize {
    let ledger = run.engine.ledger("grid").unwrap();
    ledger
        .open_orders()
        .filter(|o| matches!(&o.terms.kind, OrderKind::Trigger(t) if !t.position_level))
        .filter(|o| !o.waiting_for_parent())
        .count()
}

#[test]
fn a_mismatch_found_while_reconnecting_does_not_hold_back_protection() {
    let mut run = start("140");
    run.engine.reconnect();
    run.venue.limit_next_fill_to(number("0.4"));
    run.venue.candle(&flat(run.now(), "129"));
    let _ = run
        .engine
        .pause(
            "grid",
            run.now(),
            keeper_engine::PauseReason::PositionMismatch,
            "position changed",
        )
        .unwrap();
    run.exchange().unwrap();
    assert_eq!(run.venue.position("ETH"), number("0.4"));
    assert_eq!(entries(&run), 0);
    let stops = run.venue.open_orders().filter(|o| o.reduce_only).count();
    assert_eq!(stops, 1);
}

#[test]
fn a_pause_while_an_entry_is_rebuilt_does_not_strand_the_cell() {
    let mut run = start("140");
    let now = run.now() + 1;
    let stop = order_id(&run, "3-1-stop-1");
    run.venue.cancel_external(stop, now);
    let report = run.venue.next_report().unwrap();
    run.engine.handle("grid", now, report.payload).unwrap();
    pause_grid(&mut run);
    assert_eq!(entries(&run), 0);
    run.run_until(now).unwrap();
    resume_grid(&mut run, "140");
    assert_eq!(status(&run), keeper_engine::Status::Running);
    assert_eq!(entries(&run), 4);
}

#[test]
fn the_stop_of_a_topped_up_entry_is_replaced_under_a_new_key() {
    let mut run = start("140");
    run.venue.limit_next_fill_to(number("0.4"));
    candle(&mut run, "129");
    pause_grid(&mut run);
    resume_grid(&mut run, "129");
    assert_eq!(run.venue.position("ETH"), Decimal::ONE);
    assert_eq!(armed_cell_stops(&run), 1);
    let steps = cancel_external(&mut run, "3-1-stop-replacement");
    assert_eq!(notices(&steps).len(), 1);
    assert_eq!(armed_cell_stops(&run), 1);
    candle(&mut run, "141");
    assert_eq!(view(&run)["completed_rounds"], 1);
    assert_eq!(entries(&run), 4);
}

#[test]
fn a_refused_stop_cancellation_is_made_up_for_on_resume() {
    let mut run = start("140");
    candle(&mut run, "119");
    assert_eq!(run.venue.position("ETH"), Decimal::TWO);
    let rise = flat(run.now(), "131");
    let now = rise.close_time;
    run.venue.candle(&rise);
    while let Some(report) = run.venue.next_report() {
        run.engine.handle("grid", now, report.payload).unwrap();
    }
    let request = run.engine.next_request(now).unwrap().unwrap();
    assert!(matches!(request.write, keeper_engine::Write::Cancel { .. }));
    let refusal = keeper_engine::Answer::Rejected {
        code: "rate-limited".into(),
        message: "too many requests".into(),
    };
    run.engine.answered(now, request.id, refusal).unwrap();
    run.run_until(now).unwrap();
    assert_eq!(status(&run), keeper_engine::Status::Paused);
    assert_eq!(armed_cell_stops(&run), 2);
    resume_grid(&mut run, "131");
    assert_eq!(status(&run), keeper_engine::Status::Running);
    assert_eq!(armed_cell_stops(&run), 1);
    assert_eq!(entries(&run), 3);
}

#[test]
fn a_pause_after_a_rebuilt_entry_filled_in_part_can_be_resumed() {
    let mut run = start("140");
    cancel_external(&mut run, "3-1-stop-1");
    run.venue.limit_next_fill_to(number("0.4"));
    candle(&mut run, "129");
    pause_grid(&mut run);
    resume_grid(&mut run, "129");
    assert_eq!(status(&run), keeper_engine::Status::Running);
    assert_eq!(run.venue.position("ETH"), Decimal::ONE);
    assert_eq!(armed_cell_stops(&run), 1);
}

fn order_id(run: &Simulation, key: &str) -> keeper_hyperliquid::Cloid {
    let ledger = run.engine.ledger("grid").unwrap();
    ledger
        .open_orders()
        .find(|order| order.terms.key.as_str() == key)
        .unwrap()
        .cloid
}

#[test]
fn a_missing_exit_blocks_resume_even_if_the_position_has_not_changed() {
    let mut run = start("140");
    candle(&mut run, "129");
    pause_grid(&mut run);
    cancel_external(&mut run, "3-1-close-1");
    assert_resume_blocked(&mut run, "129", "exit");
}

#[test]
fn a_recovery_export_must_match_the_manifest() {
    let host = StrategyHost::new(Limits::LIVE).unwrap();
    for name in ["grid", "dca"] {
        let manifest = if name == "grid" {
            include_str!("../../../strategies/grid/manifest.json")
        } else {
            include_str!("../../../strategies/dca/manifest.json")
        };
        let mut manifest: Value = serde_json::from_str(manifest).unwrap();
        manifest["recovery"] = json!(name == "dca");
        let component = keeper_strategy_build::component(Source::Package(if name == "grid" {
            "keeper-strategy-grid"
        } else {
            "keeper-strategy-dca"
        }))
        .unwrap();
        let package = Package::new(&manifest.to_string(), component).unwrap();
        assert!(host.compile(&package).is_err());
    }
}

#[test]
fn offline_fills_after_flattening_are_settled_before_new_orders() {
    for (p, start_price, entry, exit, stop) in [
        (params(), "140", "129", "141", "89"),
        (short(), "100", "111", "99", "151"),
    ] {
        for partial in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let db = dir.path().join("keeper.db");
            let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
            deploy(&mut engine, &p, market(start_price)).unwrap();
            let mut run = Simulation::new(engine, venue(start_price), START);
            run.exchange().unwrap();
            candle(&mut run, entry);
            candle(&mut run, exit);
            assert_eq!(run.venue.position("ETH"), Decimal::ZERO);
            assert!(backstops(&run).is_empty());
            let bar = flat(run.now(), entry);
            let mut venue = run.venue;
            drop(run.engine);
            if partial {
                venue.limit_next_fill_to(number("0.05"));
            }
            venue.candle(&bar);
            let now = bar.close_time + 1;
            venue.mark("ETH", number(stop), now);
            assert_eq!(
                venue.position("ETH").abs(),
                if partial {
                    number("0.05")
                } else {
                    Decimal::ZERO
                }
            );
            let sent = venue.arrived().len();
            let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
            engine.load("grid", GRID.clone()).unwrap();
            let mut run = Simulation::new(engine, venue, now);
            let steps = run.exchange().unwrap();
            assert_eq!(notices(&steps).len(), 1);
            assert_ended(&run);
            let orders = &run.venue.arrived()[sent..];
            assert_eq!(orders.len(), usize::from(partial));
            if partial {
                assert!(orders[0].1.reduce_only);
                assert_eq!(orders[0].1.size, number("0.05"));
            }
        }
    }
}

#[test]
fn a_child_canceled_before_its_parent_fills_is_replaced_as_a_pair() {
    let mut run = start("140");
    let original = run.venue.arrived()[3].1.clone();
    let old = &original.attached_stop.as_ref().unwrap().key;
    let steps = cancel_external(&mut run, old.as_str());
    assert_eq!(notices(&steps).len(), 1);
    assert!(
        !run.venue
            .open_orders()
            .any(|order| order.key == original.key)
    );
    let replacement = run.venue.arrived().last().unwrap().1.clone();
    assert_ne!(replacement.key, original.key);
    assert_eq!(replacement.kind, original.kind);
    let new = &replacement.attached_stop.unwrap().key;
    assert_ne!(old, new);
    assert!(
        run.engine
            .ledger("grid")
            .unwrap()
            .open_orders()
            .any(|o| o.terms.key == *new && o.waiting_for_parent())
    );
    assert!(backstops(&run).is_empty());
    cancel_external(&mut run, new.as_str());
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        keeper_engine::Status::Paused
    );
    assert_eq!(run.venue.open_orders().count(), 0);
}

#[test]
fn a_late_partial_fill_after_parent_cancellation_still_gets_a_backstop() {
    let mut run = start("140");
    run.venue.limit_next_fill_to(number("0.05"));
    let now = run.now() + 60_000;
    run.venue.candle(&flat(run.now(), "129"));
    let open = run.venue.next_report().unwrap().payload;
    let late = run.venue.next_report().unwrap().payload;
    run.engine.handle("grid", now, open).unwrap();
    let _ = run
        .engine
        .pause("grid", now, keeper_engine::PauseReason::Requested, "pause")
        .unwrap();
    run.exchange().unwrap();
    assert_eq!(run.venue.open_orders().count(), 0);
    run.engine.handle("grid", now, late).unwrap();
    run.exchange().unwrap();
    assert_eq!(backstops(&run).len(), 1);
    assert_eq!(run.venue.position("ETH"), number("0.05"));
    assert_eq!(
        run.engine.ledger("grid").unwrap().markets()["ETH"]
            .holding
            .size,
        number("0.05")
    );
}

#[test]
fn mixed_offline_exposure_is_protected_and_paused_without_flattening_the_full_cell() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("keeper.db");
    let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
    deploy(&mut engine, &params(), market("140")).unwrap();
    let mut run = Simulation::new(engine, venue("140"), START);
    run.exchange().unwrap();
    candle(&mut run, "129");
    candle(&mut run, "141");
    let first = flat(run.now(), "129");
    let second = flat(first.close_time, "119");
    let mut venue = run.venue;
    drop(run.engine);
    venue.candle(&first);
    venue.limit_next_fill_to(number("0.05"));
    venue.candle(&second);
    assert_eq!(venue.position("ETH"), number("1.05"));
    let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
    engine.load("grid", GRID.clone()).unwrap();
    let mut run = Simulation::new(engine, venue, second.close_time);
    let steps = run.exchange().unwrap();
    assert_eq!(notices(&steps).len(), 1);
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        keeper_engine::Status::Paused
    );
    assert_eq!(backstops(&run).len(), 1);
    assert_eq!(run.venue.position("ETH"), number("1.05"));
    assert!(run.engine.ledger("grid").unwrap().end_receipt().is_none());
}

#[test]
fn a_pending_backstop_cannot_hide_the_offline_remainder() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("keeper.db");
    let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
    deploy(&mut engine, &params(), market("140")).unwrap();
    let mut run = Simulation::new(engine, venue("140"), START);
    run.exchange().unwrap();
    candle(&mut run, "129");
    candle(&mut run, "141");
    let next = flat(run.now(), "129");
    let now = next.close_time;
    run.venue.limit_next_fill_to(number("0.05"));
    run.venue.candle(&next);
    while let Some(report) = run.venue.next_report() {
        run.engine.handle("grid", now, report.payload).unwrap();
    }
    let mut venue = run.venue;
    drop(run.engine);
    let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
    engine.load("grid", GRID.clone()).unwrap();
    assert!(engine.next_request(now).unwrap().is_none());
    let sent = venue.arrived().len();
    venue.reconnect();
    let mut run = Simulation::new(engine, venue, now);
    run.exchange().unwrap();
    assert_ended(&run);
    let [(_, only)] = &run.venue.arrived()[sent..] else {
        panic!("expected just the close")
    };
    assert!(only.reduce_only && only.size == number("0.05"));
}

#[test]
fn an_unanswered_backstop_cannot_be_assumed_missing_or_sent_again() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("keeper.db");
    let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
    deploy(&mut engine, &params(), market("140")).unwrap();
    let mut run = Simulation::new(engine, venue("140"), START);
    run.exchange().unwrap();
    candle(&mut run, "129");
    candle(&mut run, "141");
    let next = flat(run.now(), "129");
    let now = next.close_time;
    run.venue.limit_next_fill_to(number("0.05"));
    run.venue.candle(&next);
    while let Some(report) = run.venue.next_report() {
        run.engine.handle("grid", now, report.payload).unwrap();
    }
    let request = run.engine.next_request(now).unwrap().unwrap();
    assert!(
        matches!(&request.write, keeper_engine::Write::Place(order) if matches!(&order.kind,OrderKind::Trigger(t) if t.position_level))
    );
    run.venue
        .inject([Some(keeper_engine::simulation::Fault::AnswerLost)]);
    let answer = run.venue.send(&request, now);
    assert_eq!(answer, keeper_engine::Answer::Unknown);
    let venue = run.venue;
    drop(run.engine);
    let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
    engine.load("grid", GRID.clone()).unwrap();
    assert_eq!(engine.unresolved().unwrap().len(), 1);
    assert!(
        venue
            .reconcile(&mut engine, "grid", now)
            .unwrap()
            .is_empty()
    );
    assert!(engine.recovering("grid"));
    assert!(engine.next_request(now).unwrap().is_none());
    let mut run = Simulation::new(engine, venue, now);
    run.exchange().unwrap();
    assert_eq!(backstops(&run).len(), 1);
    assert_eq!(run.venue.position("ETH"), number("0.05"));
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        keeper_engine::Status::Running
    );
    assert_eq!(
        run.venue
            .sent()
            .iter()
            .filter(|id| **id == request.id)
            .count(),
        1
    );
}

#[test]
fn a_stop_fill_alone_is_enough_to_begin_settlement() {
    use keeper_events::EventPayload;
    let mut run = start("140");
    candle(&mut run, "129");
    let now = run.now() + 1;
    run.venue.mark("ETH", number("90"), now);
    let mut steps = Vec::new();
    while let Some(report) = run.venue.next_report() {
        if !matches!(&report.payload, EventPayload::OrderUpdate(update) if update.status==keeper_events::OrderStatus::Triggered)
        {
            steps.extend(run.engine.handle("grid", now, report.payload).unwrap());
        }
    }
    steps.extend(run.exchange().unwrap());
    assert_eq!(notices(&steps).len(), 1);
    assert_ended(&run);
}

#[test]
fn a_gap_across_several_entries_cannot_spike_equity_at_the_previous_close() {
    let mut run = start("140");
    candle(&mut run, "139");
    candle(&mut run, "98");
    assert_eq!(run.venue.position("ETH"), Decimal::from(4));
    assert!(!run.engine.ledger("grid").unwrap().drawdown_reached());
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        keeper_engine::Status::Running
    );
}

#[test]
fn pending_entries_are_isolated_by_deployment_on_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("keeper.db");
    let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
    deploy(&mut engine, &params(), market("140")).unwrap();
    let mut other = market("140");
    other.market = "BTC".into();
    let mut input = params();
    input["market"] = json!("BTC");
    let input = input.to_string();
    let mut envelope = engine.envelope("grid").unwrap().clone();
    envelope.markets = vec!["BTC".into()];
    envelope.params_hash = Hash::of(input.as_bytes());
    engine
        .start(
            Origin::Phone,
            "other",
            START,
            GRID.clone(),
            envelope,
            &input,
            vec![other.clone()],
            vec![],
        )
        .unwrap();
    let venue = SimulatedVenue::new(vec![market("140"), other], Fees::default());
    let mut run = Simulation::new(engine, venue, START);
    run.exchange().unwrap();
    candle(&mut run, "98");
    let other_sent = run
        .venue
        .open_orders()
        .filter(|order| order.market == "BTC")
        .count();
    assert_eq!(other_sent, 8);
    let btc_book = run.engine.ledger("other").unwrap().clone();
    let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
    drop(run.engine);
    engine.load("grid", GRID.clone()).unwrap();
    engine.load("other", GRID.clone()).unwrap();
    let mut run = Simulation::new(engine, run.venue, START + 60_000);
    run.exchange().unwrap();
    assert_eq!(run.engine.ledger("other").unwrap().fills, btc_book.fills);
    assert_eq!(
        run.engine.ledger("other").unwrap().markets()["BTC"]
            .holding
            .size,
        Decimal::ZERO
    );
    assert_eq!(
        run.engine.ledger("grid").unwrap().markets()["ETH"].price,
        Some(number("98"))
    );
    assert_eq!(
        run.engine.ledger("other").unwrap().markets()["BTC"].price,
        Some(number("140"))
    );
    assert_eq!(
        run.venue
            .open_orders()
            .filter(|order| order.market == "BTC")
            .count(),
        other_sent
    );
}

#[test]
fn replayed_fills_do_not_reprice_a_later_candle() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("keeper.db");
    let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
    deploy(&mut engine, &params(), market("140")).unwrap();
    let mut run = Simulation::new(engine, venue("140"), START);
    run.exchange().unwrap();
    candle(&mut run, "98");
    candle(&mut run, "105");
    let now = run.now();
    let before = run.engine.ledger("grid").unwrap().clone();
    drop(run.engine);
    let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
    engine.load("grid", GRID.clone()).unwrap();
    let mut run = Simulation::new(engine, run.venue, now);
    run.exchange().unwrap();
    let after = run.engine.ledger("grid").unwrap();
    assert_eq!(after.fills, before.fills);
    assert_eq!(after.fees, before.fees);
    assert_eq!(after.markets(), before.markets());
    assert_eq!(after.drawdown_reached(), before.drawdown_reached());
    assert_eq!(backstops(&run).len(), 1);
}

fn grid_with_spare_margin(mut engine: Engine) -> Simulation {
    // Extra allocation means the margin gate alone cannot catch a duplicate.
    let info = market("140");
    let params = params().to_string();
    let envelope = Envelope {
        strategy: StrategyVersion::of(&GRID),
        markets: vec!["ETH".into()],
        allocated_usdc: number("350"),
        max_leverage: 2,
        max_open_orders: 10,
        max_drawdown_percent: number("40.647832267235"),
        params_hash: Hash::of(params.as_bytes()),
    };
    engine
        .start(
            Origin::Phone,
            "grid",
            START,
            GRID.clone(),
            envelope,
            &params,
            vec![info.clone()],
            vec![],
        )
        .unwrap();
    Simulation::new(
        engine,
        SimulatedVenue::new(vec![info], Fees::default()),
        START,
    )
}

#[test]
fn cancellation_before_the_partial_fill_survives_a_restart_without_an_order_id() {
    use keeper_events::{EventPayload, OrderStatus};

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("keeper.db");
    let engine = Engine::open(Store::open(&db).unwrap()).unwrap();
    let mut run = grid_with_spare_margin(engine);
    // Deliver the placement answers but withhold all opening reports.
    while let Some(request) = run.engine.next_request(START).unwrap() {
        let answer = run.venue.send(&request, START);
        run.engine.answered(START, request.id, answer).unwrap();
    }
    while let Some(report) = run.venue.next_report() {
        assert!(matches!(report.payload, EventPayload::OrderUpdate(update)
            if update.status == OrderStatus::Open));
    }
    let entry = run.venue.arrived()[3].1.clone();
    assert_eq!(entry.size, Decimal::ONE);
    let child = entry.attached_stop.unwrap().key;
    let bar = flat(run.now(), "129");
    let now = bar.close_time;
    run.run_until(now).unwrap();
    run.venue.limit_next_fill_to(number("0.05"));
    run.venue.candle(&bar);
    // Hold both reports back. The first evidence of the trade is the
    // parent's cancellation with 0.95 left after the child is canceled.
    let open = run.venue.next_report().unwrap().payload;
    let late = run.venue.next_report().unwrap().payload;
    cancel_external(&mut run, child.as_str());
    assert_eq!(run.venue.arrived().len(), 4);
    assert_eq!(run.venue.position("ETH"), number("0.05"));

    drop(run.engine);
    let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
    engine.load("grid", GRID.clone()).unwrap();
    engine.handle("grid", now, open).unwrap();
    assert!(engine.next_request(now).unwrap().is_none());
    engine.handle("grid", now, late).unwrap();
    let mut run = Simulation::new(engine, run.venue, now);
    run.exchange().unwrap();
    assert_eq!(run.venue.arrived().len(), 5);
    assert_eq!(run.venue.position("ETH"), number("0.05"));
    assert_eq!(view(&run)["cells"][3]["state"], "idle");
    assert_eq!(
        run.engine.ledger("grid").unwrap().markets()["ETH"]
            .holding
            .size,
        number("0.05")
    );
    assert_eq!(backstops(&run).len(), 1);
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        keeper_engine::Status::Paused
    );
}

#[test]
fn a_canceled_child_never_causes_a_second_entry_before_the_parent_is_accounted_for() {
    let engine = Engine::open(Store::in_memory().unwrap()).unwrap();
    let mut run = grid_with_spare_margin(engine);
    run.exchange().unwrap();
    let (id, entry) = run.venue.arrived()[3].clone();
    run.engine.bind_order(START, id, 101).unwrap();
    let child = entry.attached_stop.unwrap().key;
    let now = run.now() + 60_000;
    run.venue.limit_next_fill_to(number("0.05"));
    let bar = flat(run.now(), "129");
    run.run_until(now).unwrap();
    run.venue.candle(&bar);
    let open = run.venue.next_report().unwrap().payload;
    let late = run.venue.next_report().unwrap().payload;
    run.engine.handle("grid", now, open).unwrap();
    cancel_external(&mut run, child.as_str());
    assert_eq!(run.venue.arrived().len(), 4);
    assert_eq!(
        run.engine
            .ledger("grid")
            .unwrap()
            .awaiting_comparison()
            .count(),
        1
    );
    run.engine.handle("grid", now, late).unwrap();
    run.engine
        .confirm_remainders("grid", now, &[entry.key])
        .unwrap();
    run.exchange().unwrap();
    assert_eq!(run.venue.arrived().len(), 5);
    assert_eq!(
        run.engine.ledger("grid").unwrap().markets()["ETH"]
            .holding
            .size,
        number("0.05")
    );
    assert_eq!(backstops(&run).len(), 1);
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        keeper_engine::Status::Paused
    );
}

#[test]
fn a_canceled_parents_child_does_not_consume_the_external_stop_repair() {
    let mut run = start("140");
    let (id, entry) = run.venue.arrived()[3].clone();
    run.engine.bind_order(START, id, 101).unwrap();
    let steps = cancel_external(&mut run, entry.key.as_str());
    assert!(notices(&steps).is_empty());
    assert_eq!(
        run.engine
            .ledger("grid")
            .unwrap()
            .awaiting_comparison()
            .count(),
        1
    );
    run.engine
        .confirm_remainders("grid", run.now(), &[entry.key])
        .unwrap();
    assert!(notices(&run.exchange().unwrap()).is_empty());
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        keeper_engine::Status::Paused
    );
    assert_eq!(run.venue.arrived().len(), 4);
}

#[test]
fn a_known_position_change_blocks_automatic_closing_but_allows_a_phone_close() {
    use keeper_engine::{Approved, Circumstances, Loosening, PauseReason, Verdict};
    let mut store = Store::in_memory().unwrap();
    let device = [1; 65];
    store
        .pair(
            START,
            &keeper_engine::Phone {
                channel_key: device,
                command_key: [2; 65],
                claims_sha256: [3; 32],
                receipt: vec![],
            },
            1,
        )
        .unwrap();
    let mut engine = Engine::open(store).unwrap();
    deploy(&mut engine, &params(), market("140")).unwrap();
    let mut run = Simulation::new(engine, venue("140"), START);
    run.exchange().unwrap();
    run.venue.limit_next_fill_to(number("0.4"));
    candle(&mut run, "129");
    let now = run.now();
    let _ = run
        .engine
        .pause(
            "grid",
            now,
            PauseReason::PositionMismatch,
            "position changed",
        )
        .unwrap();
    run.exchange().unwrap();
    run.venue.limit_next_fill_to(number("0.35"));
    run.venue.mark("ETH", number("90"), now + 1);
    run.exchange().unwrap();
    let ledger = run.engine.ledger("grid").unwrap();
    assert_eq!(
        ledger.end_receipt().unwrap().error.as_deref(),
        Some("position-mismatch")
    );
    assert_eq!(run.venue.position("ETH"), number("0.05"));
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        keeper_engine::Status::Paused
    );
    let close = Approved {
        id: [2; 16],
        device,
        issued_at: now,
        expires_at: now + 1_000,
        engagement: None,
        what: Loosening::Close {
            deployment: "grid".into(),
            envelope: run.engine.envelope("grid").unwrap().clone(),
        },
    };
    let (verdict, _) = run
        .engine
        .loosen(now, &close, Circumstances::default())
        .unwrap();
    assert!(matches!(
        verdict,
        Verdict::End {
            repeated: false,
            ..
        }
    ));
    run.exchange().unwrap();
    run.exchange().unwrap();
    assert_ended(&run);
}

#[test]
fn an_external_second_cancel_is_persistent_across_restart() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("keeper.db");
    let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
    deploy(&mut engine, &params(), market("140")).unwrap();
    let mut run = Simulation::new(engine, venue("140"), START);
    run.exchange().unwrap();
    candle(&mut run, "129");
    let original = backstops(&run)[0].key.clone();
    cancel_external(&mut run, original.as_str());
    let replacement = backstops(&run)[0].key.clone();
    let now = run.now() + 1;
    drop(run.engine);
    let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
    engine.load("grid", GRID.clone()).unwrap();
    let mut run = Simulation::new(engine, run.venue, now);
    run.exchange().unwrap();
    let steps = cancel_external(&mut run, replacement.as_str());
    assert_eq!(notices(&steps).len(), 1);
    assert!(backstops(&run).is_empty());
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        keeper_engine::Status::Paused
    );
}

#[test]
fn a_replayed_entry_followed_by_an_offline_exit_does_not_send_a_stale_backstop() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("keeper.db");
    let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
    deploy(&mut engine, &params(), market("140")).unwrap();
    let mut run = Simulation::new(engine, venue("140"), START);
    run.exchange().unwrap();
    let first = flat(START, "129");
    run.venue.candle(&first);
    while let Some(report) = run.venue.next_report() {
        run.engine
            .handle("grid", first.close_time, report.payload)
            .unwrap();
    }
    let backstop = run.engine.next_request(first.close_time).unwrap().unwrap();
    assert!(
        matches!(&backstop.write,keeper_engine::Write::Place(order) if matches!(&order.kind,OrderKind::Trigger(t) if t.position_level))
    );
    let exit = run.engine.next_request(first.close_time).unwrap().unwrap();
    let answer = run.venue.send(&exit, first.close_time);
    run.engine
        .answered(first.close_time, exit.id, answer)
        .unwrap();
    drop(run.engine);
    let next = flat(first.close_time, "141");
    run.venue.candle(&next);
    let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
    engine.load("grid", GRID.clone()).unwrap();
    let mut run = Simulation::new(engine, run.venue, next.close_time);
    run.exchange().unwrap();
    assert_eq!(run.venue.position("ETH"), Decimal::ZERO);
    assert!(backstops(&run).is_empty());
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        keeper_engine::Status::Running
    );
    candle(&mut run, "129");
    assert_eq!(backstops(&run).len(), 1);
}

fn on_disk(p: &Value, start_price: &str) -> (tempfile::TempDir, Simulation) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("keeper.db");
    let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
    deploy(&mut engine, p, market(start_price)).unwrap();
    let mut run = Simulation::new(engine, venue(start_price), START);
    run.exchange().unwrap();
    (dir, run)
}

fn restart(run: Simulation, dir: &tempfile::TempDir) -> Simulation {
    let now = run.now();
    drop(run.engine);
    let mut engine = Engine::open(Store::open(&dir.path().join("keeper.db")).unwrap()).unwrap();
    engine.load("grid", GRID.clone()).unwrap();
    let mut venue = run.venue;
    venue.reconnect();
    let mut run = Simulation::new(engine, venue, now);
    run.exchange().unwrap();
    run
}

fn pause_grid(run: &mut Simulation) {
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
}

fn resume_grid(run: &mut Simulation, price: &str) -> Vec<keeper_engine::Step> {
    let mut steps = request_resume(run, price);
    steps.extend(run.exchange().unwrap());
    steps
}

fn request_resume(run: &mut Simulation, price: &str) -> Vec<keeper_engine::Step> {
    let holding = &run.engine.ledger("grid").unwrap().markets()["ETH"].holding;
    let positions = holding
        .entry_price()
        .map(|entry_price| keeper_events::Position {
            market: "ETH".into(),
            size: holding.size,
            entry_price: entry_price.round_dp(6),
        })
        .into_iter()
        .collect();
    run.engine
        .resume("grid", run.now(), vec![market(price)], positions, false)
        .unwrap()
}

#[test]
fn an_exit_during_resume_waits_for_leverage_before_opening_the_next_round() {
    use keeper_engine::{Status, Write};
    use keeper_events::EventPayload;
    for stop_first in [true, false] {
        let mut run = start("140");
        candle(&mut run, "129");
        pause_grid(&mut run);
        let next = flat(run.now(), "141");
        let now = next.close_time;
        run.run_until(now).unwrap();
        run.venue.candle(&next);
        request_resume(&mut run, "141");
        let leverage = run.engine.next_request(now).unwrap().unwrap();
        assert!(matches!(leverage.write, Write::SetLeverage { .. }));
        let mut reports = std::iter::from_fn(|| run.venue.next_report()).collect::<Vec<_>>();
        if stop_first {
            reports.sort_by_key(|report| !matches!(&report.payload, EventPayload::OrderUpdate(update) if update.order.as_str()=="3-1-stop-1"));
        }
        for report in reports {
            run.engine.handle("grid", now, report.payload).unwrap();
        }
        assert_eq!(
            run.engine.deployment("grid").unwrap().status(),
            Status::Running,
            "{:?}",
            run.engine.ledger("grid").unwrap().pause()
        );
        assert!(run.engine.next_request(now).unwrap().is_none());
        let answer = run.venue.send(&leverage, now);
        run.engine.answered(now, leverage.id, answer).unwrap();
        run.exchange().unwrap();
        assert_eq!(
            run.engine.deployment("grid").unwrap().status(),
            Status::Running,
            "{:?}",
            run.engine.ledger("grid").unwrap().pause()
        );
        assert_eq!(run.venue.open_orders().count(), 8);
        assert_eq!(view(&run)["completed_rounds"], 1);
        assert_eq!(
            run.venue
                .arrived()
                .iter()
                .filter(|(_, o)| o.key.as_str() == "3-2-open-1")
                .count(),
            1
        );
    }
}

#[test]
fn a_paused_grid_restarts_paused_and_only_repartitions_empty_cells_on_resume() {
    use keeper_engine::Status;
    for (p, start_price, entry, mark, limit) in [
        (params(), "140", "129", "115", "115.57"),
        (short(), "100", "111", "125", "124.38"),
    ] {
        let (dir, mut run) = on_disk(&p, start_price);
        candle(&mut run, entry);
        pause_grid(&mut run);
        let kept: Vec<_> = run.venue.open_orders().cloned().collect();
        assert_eq!(kept.len(), 3);
        assert!(kept.iter().all(|order| order.reduce_only));
        candle(&mut run, mark);
        let mut run = restart(run, &dir);
        assert_eq!(
            run.engine.deployment("grid").unwrap().status(),
            Status::Paused
        );
        assert_eq!(run.venue.open_orders().count(), 3);
        let before = run.venue.arrived().len();
        resume_grid(&mut run, mark);
        assert_eq!(
            run.engine.deployment("grid").unwrap().status(),
            Status::Running
        );
        assert_eq!(run.venue.position("ETH").abs(), Decimal::TWO);
        assert_eq!(run.venue.open_orders().count(), 9);
        assert!(
            kept.iter()
                .all(|old| run.venue.open_orders().any(|order| order == old))
        );
        let new: Vec<_> = run.venue.arrived()[before..]
            .iter()
            .filter(|(_, order)| !order.reduce_only)
            .collect();
        assert_eq!(new.len(), 3);
        assert_eq!(new.iter().filter(|(_,o)| matches!(&o.kind, OrderKind::Limit(l) if l.time_in_force == TimeInForce::Ioc && l.price == number(limit))).count(), 1);
        assert!(new.iter().all(|(_, o)| o.attached_stop.is_some()));
        run.engine
            .deployment("grid")
            .unwrap()
            .verify(run.engine.store())
            .unwrap();
    }
}

#[test]
fn same_minute_recovery_replaces_only_the_stale_entry_at_the_mark() {
    use keeper_events::EventPayload;
    for (p, start_price, entry, mark, limit, stale) in [
        (params(), "140", "129", "115", "115.57", "2-1-open-1"),
        (short(), "100", "111", "125", "124.38", "1-1-open-1"),
    ] {
        let (dir, mut run) = on_disk(&p, start_price);
        candle(&mut run, entry);
        let kept: Vec<_> = run
            .venue
            .open_orders()
            .filter(|o| {
                o.key.as_str() != stale
                    && !o.key.as_str().starts_with(&stale.replace("open", "stop"))
            })
            .cloned()
            .collect();
        assert_eq!(kept.len(), 7);
        let before = run.venue.arrived().len();
        run.venue.mark("ETH", number(mark), run.now() + 10_000);
        let run = restart(run, &dir);
        assert!(!run.engine.recovering("grid"));
        assert_eq!(run.venue.open_orders().count(), 7);
        assert!(
            kept.iter()
                .all(|old| run.venue.open_orders().any(|o| o == old))
        );
        let [(_, order)] = &run.venue.arrived()[before..] else {
            panic!("expected one inventory order")
        };
        assert!(
            matches!(&order.kind, OrderKind::Limit(l) if l.time_in_force == TimeInForce::Ioc && l.price == number(limit))
        );
        assert!(order.attached_stop.is_some());
        let run = restart(run, &dir);
        assert_eq!(run.venue.arrived().len(), before + 1);
        let events = run.engine.store().log("grid", 0).unwrap();
        assert_eq!(
            events
                .iter()
                .filter(|s| matches!(s.event.payload, EventPayload::Start(_)))
                .count(),
            1
        );
        run.engine
            .deployment("grid")
            .unwrap()
            .verify(run.engine.store())
            .unwrap();
    }
}

#[test]
fn a_pending_top_up_uses_the_recovery_mark_without_duplicating_the_stop() {
    use keeper_events::EventPayload;
    for (p, start, old, mark, limit) in [
        (params(), "125", "126", "115", "115.57"),
        (short(), "115", "114", "125", "124.38"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(Store::open(&dir.path().join("keeper.db")).unwrap()).unwrap();
        deploy(&mut engine, &p, market(start)).unwrap();
        let mut venue = venue(start);
        venue.limit_next_fill_to(number("0.4"));
        let mut run = Simulation::new(engine, venue, START);
        run.exchange().unwrap();
        let stop = run.venue.arrived()[3]
            .1
            .attached_stop
            .as_ref()
            .unwrap()
            .key
            .clone();
        let before = run.venue.arrived().len();
        let next = flat(START, old);
        let now = next.close_time;
        run.engine
            .handle("grid", now, EventPayload::CandleClosed(next))
            .unwrap();
        run.venue.mark("ETH", number(mark), now);
        let run = restart(Simulation::new(run.engine, run.venue, now), &dir);
        let gaps: Vec<_> = run.venue.arrived()[before..]
            .iter()
            .filter(|(_, o)| !o.reduce_only && o.size == number("0.6"))
            .collect();
        assert_eq!(gaps.len(), 1);
        assert!(
            matches!(&gaps[0].1.kind, OrderKind::Limit(l) if l.price == number(limit)
            && l.time_in_force == TimeInForce::Ioc),
            "{:?}",
            gaps[0].1
        );
        assert!(gaps[0].1.attached_stop.is_none());
        assert!(run.venue.open_orders().any(|o| o.key == stop));
        let after = run.venue.arrived().len();
        let run = restart(run, &dir);
        assert_eq!(run.venue.arrived().len(), after);
        run.engine
            .deployment("grid")
            .unwrap()
            .verify(run.engine.store())
            .unwrap();
    }
}

#[test]
fn repricing_the_fifth_gap_does_not_renew_its_budget() {
    use keeper_events::EventPayload;
    let dir = tempfile::tempdir().unwrap();
    let mut run = partial_inventory_with(
        Engine::open(Store::open(&dir.path().join("keeper.db")).unwrap()).unwrap(),
    );
    for _ in 0..4 {
        run.venue.limit_next_fill_to(number("0.1"));
        candle(&mut run, "125");
    }
    let next = flat(run.now(), "126");
    let now = next.close_time;
    run.engine
        .handle("grid", now, EventPayload::CandleClosed(next))
        .unwrap();
    run.venue.mark("ETH", number("125"), now);
    run.venue.limit_next_fill_to(number("0.1"));
    let mut run = restart(Simulation::new(run.engine, run.venue, now), &dir);
    assert_eq!(run.venue.position("ETH"), number("0.9"));
    assert_eq!(run.venue.arrived().len(), 10);
    assert!(
        matches!(&run.venue.arrived()[9].1.kind, OrderKind::Limit(l) if l.price == number("125.62"))
    );
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        keeper_engine::Status::Paused
    );
    candle(&mut run, "126");
    assert_eq!(run.venue.arrived().len(), 10);
}

#[test]
fn recovery_keeps_a_partial_resting_entry_and_waits_for_submitted_top_ups() {
    use keeper_events::EventPayload;
    let (dir, mut run) = on_disk(&params(), "140");
    run.venue.limit_next_fill_to(number("0.4"));
    candle(&mut run, "129");
    let before = run.venue.sent().len();
    run.venue.mark("ETH", number("125"), run.now());
    let run = restart(run, &dir);
    assert_eq!(run.venue.sent().len(), before);
    assert!(
        run.venue
            .open_orders()
            .any(|order| order.key.as_str() == "3-1-open-1" && order.size == number("0.6"))
    );

    let dir = tempfile::tempdir().unwrap();
    let mut run = partial_inventory_with(
        Engine::open(Store::open(&dir.path().join("keeper.db")).unwrap()).unwrap(),
    );
    let next = flat(START, "126");
    let now = next.close_time;
    run.engine
        .handle("grid", now, EventPayload::CandleClosed(next))
        .unwrap();
    let request = run.engine.next_request(now).unwrap().unwrap();
    run.venue.send(&request, now);
    run.venue.mark("ETH", number("124"), now);
    let run = restart(Simulation::new(run.engine, run.venue, now), &dir);
    assert_eq!(
        run.venue
            .arrived()
            .iter()
            .filter(|(_, o)| !o.reduce_only && o.size == number("0.6"))
            .count(),
        1
    );
    assert_eq!(run.venue.position("ETH"), Decimal::ONE);
    assert_eq!(run.engine.ledger("grid").unwrap().fills, 2);
}

#[test]
fn a_pending_entry_is_withdrawn_locally_when_its_cell_changes() {
    use keeper_engine::Write;
    for (old, mark, unchanged, immediate, limit) in [
        ("140", "125", 3, 1, "125.62"),
        ("125", "140", 3, 0, "0"),
        ("125", "115", 2, 2, "115.57"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("keeper.db");
        let mut engine = Engine::open(Store::open(&db).unwrap()).unwrap();
        deploy(&mut engine, &params(), market(old)).unwrap();
        let mut venue = venue("140");
        let request = engine.next_request(START).unwrap().unwrap();
        assert!(matches!(request.write, Write::SetLeverage { .. }));
        engine
            .answered(START, request.id, venue.send(&request, START))
            .unwrap();
        venue.mark("ETH", number(mark), START + 1);
        let run = restart(Simulation::new(engine, venue, START + 1), &dir);
        assert!(!run.engine.recovering("grid"));
        assert_eq!(
            run.venue.sent().len(),
            5,
            "{old} {mark} {:?}",
            run.venue.arrived()
        );
        let entries = run.venue.arrived();
        assert_eq!(entries.len(), 4);
        assert_eq!(
            entries
                .iter()
                .filter(|(_, o)| o.key.as_str().ends_with("open-1"))
                .count(),
            unchanged
        );
        assert_eq!(entries.iter().filter(|(_,o)| matches!(&o.kind,OrderKind::Limit(l) if l.time_in_force == TimeInForce::Ioc && l.price == number(limit))).count(), immediate);
    }
}

#[test]
fn resuming_a_partial_entry_only_buys_the_missing_quantity_and_preserves_protection() {
    for ioc in [false, true] {
        let mut run = if ioc {
            partial_inventory()
        } else {
            let mut run = start("140");
            run.venue.limit_next_fill_to(number("0.4"));
            candle(&mut run, "129");
            run
        };
        pause_grid(&mut run);
        let kept: Vec<_> = run.venue.open_orders().cloned().collect();
        assert_eq!(kept.len(), if ioc { 2 } else { 1 });
        candle(&mut run, "135");
        let before = run.venue.arrived().len();
        resume_grid(&mut run, "135");
        let gap = run.venue.arrived()[before..]
            .iter()
            .find(|(_, order)| order.key.as_str().starts_with("3-1-open-"))
            .unwrap();
        assert_eq!(gap.1.size, number("0.6"));
        assert!(gap.1.attached_stop.is_none());
        assert_eq!(run.venue.position("ETH"), Decimal::ONE);
        assert!(
            kept.iter()
                .all(|old| run.venue.open_orders().any(|order| order == old))
        );
        assert_eq!(run.venue.open_orders().count(), 9);
        candle(&mut run, "141");
        assert_eq!(view(&run)["completed_rounds"], 1);
        assert_eq!(run.venue.position("ETH"), Decimal::ZERO);
    }
}

#[test]
fn a_refused_reentry_pauses_and_notifies_once_and_can_be_resumed() {
    use keeper_engine::Status;
    let (dir, mut run) = on_disk(&params(), "140");
    candle(&mut run, "129");
    // The user spent the free balance elsewhere while this leg was closing.
    run.venue = run.venue.with_isolated_margin(number("150"));
    let steps = candle(&mut run, "141");
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        Status::Paused
    );
    assert_eq!(
        notices(&steps)
            .iter()
            .filter(|note| note.contains("perpMarginRejected"))
            .count(),
        1
    );
    assert_eq!(run.venue.open_orders().count(), 0);
    let mut run = restart(run, &dir);
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        Status::Paused
    );
    run.venue = run.venue.with_isolated_margin(number("300"));
    resume_grid(&mut run, "141");
    assert_eq!(run.venue.open_orders().count(), 8);
    assert_eq!(view(&run)["completed_rounds"], 1);
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        Status::Running
    );
}

#[test]
fn a_changed_position_stays_irreversible_but_either_end_is_available() {
    use keeper_engine::{
        Approved, Circumstances, Command, Loosening, PauseReason, Refusal, Status, Tightening,
        Verdict,
    };
    for close in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let mut store = Store::open(&dir.path().join("keeper.db")).unwrap();
        let device = [1; 65];
        store
            .pair(
                START,
                &keeper_engine::Phone {
                    channel_key: device,
                    command_key: [2; 65],
                    claims_sha256: [3; 32],
                    receipt: vec![],
                },
                1,
            )
            .unwrap();
        let mut engine = Engine::open(store).unwrap();
        deploy(&mut engine, &params(), market("140")).unwrap();
        let mut run = Simulation::new(engine, venue("140"), START);
        run.exchange().unwrap();
        candle(&mut run, "129");
        pause_grid(&mut run);
        let now = run.now();
        let mismatch = run
            .engine
            .resume("grid", now, vec![market("129")], vec![], true)
            .unwrap_err();
        assert!(matches!(
            mismatch,
            keeper_engine::Error::NotAllowed(Refusal::PositionMismatch)
        ));
        let mut run = restart(run, &dir);
        let ledger = run.engine.ledger("grid").unwrap();
        let pause = ledger.pause().unwrap();
        assert!(
            pause
                .causes
                .iter()
                .any(|cause| cause.reason == PauseReason::PositionMismatch)
        );
        assert!(
            !run.engine
                .deployment("grid")
                .unwrap()
                .manifest()
                .resume_after_position_change
        );
        let envelope = run.engine.envelope("grid").unwrap().clone();
        let approval = |what| Approved {
            id: [2; 16],
            device,
            issued_at: now,
            expires_at: now + 1000,
            engagement: None,
            what,
        };
        let resume = approval(Loosening::Resume {
            deployment: "grid".into(),
            envelope: envelope.clone(),
            pause: pause.id,
            accept_changed_positions: true,
        });
        let (verdict, _) = run
            .engine
            .loosen(
                now,
                &resume,
                Circumstances {
                    markets: vec![market("129")],
                    positions: vec![keeper_events::Position {
                        market: "ETH".into(),
                        size: Decimal::ONE,
                        entry_price: number("130"),
                    }],
                    obstacle: None,
                },
            )
            .unwrap();
        assert_eq!(verdict, Verdict::Refused(Refusal::PositionMismatch));
        if close {
            let mut close = approval(Loosening::Close {
                deployment: "grid".into(),
                envelope,
            });
            close.id = [3; 16];
            run.engine
                .loosen(now, &close, Circumstances::default())
                .unwrap();
        } else {
            run.engine
                .obey(
                    now,
                    &Command {
                        id: [3; 16],
                        what: Tightening::End("grid".into()),
                    },
                )
                .unwrap();
        }
        run.exchange().unwrap();
        if close {
            assert_ended(&run);
        } else {
            assert_eq!(
                run.engine.deployment("grid").unwrap().status(),
                Status::Ended
            );
            assert_eq!(run.venue.position("ETH"), Decimal::ONE);
            assert_eq!(run.venue.open_orders().count(), 2);
            assert!(
                run.venue
                    .open_orders()
                    .all(|o| matches!(o.kind, OrderKind::Trigger(_)))
            );
        }
    }
}

#[test]
fn a_recovery_cancellation_waits_for_a_new_mark_and_all_racing_fills() {
    use keeper_engine::{Status, Write};
    for fill in ["0", "0.4", "1"] {
        let (dir, mut run) = on_disk(&params(), "140");
        let now = START + 10_000;
        run.venue.mark("ETH", number("125"), now);
        let mut venue = run.venue;
        drop(run.engine);
        let mut engine = Engine::open(Store::open(&dir.path().join("keeper.db")).unwrap()).unwrap();
        engine.load("grid", GRID.clone()).unwrap();
        venue.reconcile(&mut engine, "grid", now).unwrap();
        assert!(engine.recovering("grid"));
        let cancellation = engine.next_request(now).unwrap().unwrap();
        assert!(matches!(cancellation.write, Write::Cancel { .. }));
        if fill != "0" {
            venue.limit_next_fill_to(number(fill));
            venue.candle(&flat(START, "129"));
        }
        venue.mark("ETH", number("135"), now + 1);
        let answer = venue.send(&cancellation, now + 1);
        engine.answered(now + 1, cancellation.id, answer).unwrap();
        assert!(engine.next_request(now + 1).unwrap().is_none());
        let mut run = Simulation::new(engine, venue, now + 1);
        run.exchange().unwrap();
        assert_eq!(
            run.engine.deployment("grid").unwrap().status(),
            Status::Running,
            "{fill}: {:?}",
            run.engine.ledger("grid").unwrap().pause()
        );
        assert!(!run.engine.recovering("grid"));
        let entries: Vec<_> = run.venue.arrived()[4..]
            .iter()
            .filter(|(_, order)| !order.reduce_only)
            .collect();
        match fill {
            "0" => {
                assert_eq!(entries.len(), 1);
                assert!(
                    matches!(&entries[0].1.kind,OrderKind::Limit(l) if l.price == number("130") && l.time_in_force==TimeInForce::Gtc)
                );
            }
            "0.4" => {
                assert_eq!(entries.len(), 1);
                assert_eq!(entries[0].1.size, number("0.6"));
                assert!(
                    matches!(&entries[0].1.kind,OrderKind::Limit(l) if l.price == number("135.67") && l.time_in_force==TimeInForce::Ioc)
                );
                assert_eq!(run.venue.position("ETH"), Decimal::ONE);
            }
            _ => {
                assert!(entries.is_empty());
                assert_eq!(run.venue.position("ETH"), Decimal::ONE);
            }
        }
        assert_eq!(
            run.venue.open_orders().count(),
            if fill == "0" { 8 } else { 9 }
        );
        let after = run.venue.sent().len();
        let run = restart(run, &dir);
        assert_eq!(run.venue.sent().len(), after);
    }
}

#[test]
fn an_acknowledged_cancellation_cannot_release_a_grid_before_the_terminal_report() {
    let (dir, mut run) = on_disk(&params(), "140");
    let now = START + 10_000;
    run.venue.mark("ETH", number("125"), now);
    let mut venue = run.venue;
    drop(run.engine);
    let reopen = || {
        let mut engine = Engine::open(Store::open(&dir.path().join("keeper.db")).unwrap()).unwrap();
        engine.load("grid", GRID.clone()).unwrap();
        engine
    };
    let mut engine = reopen();
    venue.reconcile(&mut engine, "grid", now).unwrap();
    let cancel = engine.next_request(now).unwrap().unwrap();
    assert!(matches!(cancel.write, keeper_engine::Write::Cancel { .. }));
    // The answer precedes the venue's terminal report, and the first
    // comparison still sees the parent and child in the book.
    engine
        .answered(now, cancel.id, keeper_engine::Answer::Accepted)
        .unwrap();
    drop(engine);
    let mut engine = reopen();
    venue.reconcile(&mut engine, "grid", now + 1).unwrap();
    assert!(engine.recovering("grid"));
    assert!(engine.next_request(now + 1).unwrap().is_none());
    venue.send(&cancel, now + 2);
    let mut run = Simulation::new(engine, venue, now + 2);
    run.exchange().unwrap();
    assert_eq!(run.venue.arrived().len(), 5);
    assert!(!run.engine.recovering("grid"));
    assert_eq!(run.venue.open_orders().count(), 6);
}

#[test]
fn a_loss_side_resume_hands_over_the_position_while_the_safe_side_rests() {
    use keeper_engine::Status;
    for (p, start_price, entry, danger, safe) in [
        (params(), "140", "129", "95", "145"),
        (short(), "100", "111", "145", "95"),
    ] {
        let (dir, mut run) = on_disk(&p, start_price);
        candle(&mut run, entry);
        pause_grid(&mut run);
        let before = run.venue.arrived().len();
        run.venue.mark("ETH", number(danger), run.now() + 1);
        let mut run = restart(run, &dir);
        let status = |run: &Simulation| run.engine.deployment("grid").unwrap().status();
        assert_eq!(status(&run), Status::Paused);
        resume_grid(&mut run, danger);
        assert_eq!(status(&run), Status::Ended);
        assert_eq!(run.venue.position("ETH").abs(), Decimal::ONE);
        assert_eq!(run.venue.arrived().len(), before);
        assert_eq!(run.venue.open_orders().count(), 2);
        assert!(
            run.venue
                .open_orders()
                .all(|o| matches!(o.kind, OrderKind::Trigger(_)))
        );
        let ledger = run.engine.ledger("grid").unwrap();
        let receipt = ledger.end_receipt().unwrap();
        assert_eq!(receipt.remaining.as_ref().unwrap().len(), 2);

        let mut run = start_with(&p, start_price);
        pause_grid(&mut run);
        candle(&mut run, safe);
        resume_grid(&mut run, safe);
        assert_eq!(status(&run), Status::Running);
        assert_eq!(run.venue.position("ETH"), Decimal::ZERO);
        assert_eq!(run.venue.open_orders().count(), 8);
    }
}

#[test]
fn a_restart_on_the_loss_side_keeps_the_orders_and_the_grid() {
    use keeper_engine::Status;
    for (p, start_price, entry, danger, exit) in [
        (params(), "140", "129", "95", "141"),
        (short(), "100", "111", "145", "99"),
    ] {
        let (dir, mut run) = on_disk(&p, start_price);
        candle(&mut run, entry);
        let book = |run: &Simulation| {
            let orders = run.venue.open_orders();
            let mut keys: Vec<_> = orders.map(|order| order.key.clone()).collect();
            keys.sort();
            keys
        };
        let (before, sent) = (book(&run), run.venue.arrived().len());
        run.venue.mark("ETH", number(danger), run.now() + 1);
        // Once is enough to say it, however often the connection drops.
        let mut run = restart(restart(run, &dir), &dir);
        assert_eq!(
            run.engine.deployment("grid").unwrap().status(),
            Status::Running
        );
        assert_eq!(book(&run), before);
        assert_eq!(run.venue.arrived().len(), sent);
        assert_eq!(told(&run, "Grid outside its range"), 1);
        // The price comes back, and the round goes on where it was.
        candle(&mut run, entry);
        candle(&mut run, exit);
        assert_eq!(run.venue.position("ETH"), Decimal::ZERO);
        assert_eq!(book(&run).len(), 8);
        assert!(
            run.engine
                .deployment("grid")
                .unwrap()
                .view()
                .unwrap()
                .contains(r#""completed_rounds":1"#)
        );
    }
}

#[test]
fn a_cell_without_an_entry_waits_on_the_loss_side_for_the_price_to_return() {
    use keeper_engine::Status;
    use keeper_events::EventPayload;
    for (p, start, old, danger, back) in [
        (params(), "125", "126", "95", "115"),
        (short(), "115", "114", "145", "125"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut engine = Engine::open(Store::open(&dir.path().join("keeper.db")).unwrap()).unwrap();
        deploy(&mut engine, &p, market(start)).unwrap();
        let mut venue = venue(start);
        venue.limit_next_fill_to(number("0.4"));
        let mut run = Simulation::new(engine, venue, START);
        run.exchange().unwrap();
        // The next top-up is still on its way out when the machine stops.
        let next = flat(START, old);
        let now = next.close_time;
        run.engine
            .handle("grid", now, EventPayload::CandleClosed(next))
            .unwrap();
        run.venue.mark("ETH", number(danger), now);
        let sent = run.venue.arrived().len();
        let held = run.venue.position("ETH");
        let mut run = restart(Simulation::new(run.engine, run.venue, now), &dir);
        assert_eq!(
            run.engine.deployment("grid").unwrap().status(),
            Status::Running
        );
        let opened = |run: &Simulation| {
            let sent = &run.venue.arrived()[sent..];
            sent.iter().filter(|(_, order)| !order.reduce_only).count()
        };
        assert_eq!(opened(&run), 0);
        assert_eq!(run.venue.position("ETH"), held);
        candle(&mut run, back);
        assert!(opened(&run) >= 1);
        assert!(run.venue.position("ETH").abs() > held.abs());
        run.engine
            .deployment("grid")
            .unwrap()
            .verify(run.engine.store())
            .unwrap();
    }
}

/// How often the user was told `title`.
fn told(run: &Simulation, title: &str) -> usize {
    let entries = run.engine.store().log("grid", 0).unwrap();
    entries
        .iter()
        .filter_map(|entry| entry.outcome.as_ref())
        .filter(|outcome| format!("{outcome:?}").contains(title))
        .count()
}

#[test]
fn a_kill_switch_during_recovery_keeps_entries_out_until_a_separate_resume() {
    use keeper_engine::{Refusal, Status};
    let (dir, mut run) = on_disk(&params(), "140");
    let now = run.now() + 100;
    run.venue.mark("ETH", number("115"), now);
    run.engine.reconnect();
    run.venue.reconcile(&mut run.engine, "grid", now).unwrap();
    assert!(run.engine.recovering("grid"));
    let _ = run.engine.engage_kill_switch(now);
    let mut run = restart(run, &dir);
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        Status::Paused
    );
    assert_eq!(run.venue.open_orders().count(), 0);
    assert!(matches!(
        run.engine
            .resume("grid", now, vec![market("115")], vec![], false),
        Err(keeper_engine::Error::NotAllowed(Refusal::KillSwitchEngaged))
    ));
    run.engine.release_kill_switch(now).unwrap();
    let mut run = restart(run, &dir);
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        Status::Paused
    );
    assert_eq!(run.venue.open_orders().count(), 0);
    resume_grid(&mut run, "115");
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        Status::Running
    );
    assert_eq!(run.venue.arrived().len(), 8);
}

#[test]
fn a_pause_cannot_be_resumed_while_a_parent_can_still_fill() {
    use keeper_engine::{Error, Refusal, Status};
    let mut run = start("140");
    let now = run.now();
    let _ = run
        .engine
        .pause("grid", now, keeper_engine::PauseReason::Requested, "pause")
        .unwrap();
    let reply = run
        .engine
        .resume("grid", now, vec![market("125")], vec![], false);
    assert!(matches!(reply, Err(Error::NotAllowed(Refusal::WrongState))));
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        Status::Paused
    );
    run.exchange().unwrap();
    resume_grid(&mut run, "125");
    assert_eq!(
        run.engine.deployment("grid").unwrap().status(),
        Status::Running
    );
    assert_eq!(run.venue.open_orders().count(), 6);
}

#[test]
fn a_delayed_candle_cannot_reprice_an_inventory_gap_after_recovery() {
    use keeper_events::EventPayload;
    let dir = tempfile::tempdir().unwrap();
    let mut run = partial_inventory_with(
        Engine::open(Store::open(&dir.path().join("keeper.db")).unwrap()).unwrap(),
    );
    let mut late = flat(START, "130");
    late.close_time = START + 500;
    run.run_until(START + 1_000).unwrap();
    run.venue.mark("ETH", number("115"), run.now());
    run = restart(run, &dir);
    let before = run.venue.arrived().len();
    run.engine
        .handle("grid", run.now(), EventPayload::CandleClosed(late))
        .unwrap();
    run.exchange().unwrap();
    assert_eq!(run.venue.arrived().len(), before);
    assert_eq!(
        run.engine.ledger("grid").unwrap().markets()["ETH"].price,
        Some(number("115"))
    );
    candle(&mut run, "126");
    assert!(run.venue.arrived().len() > before);
}

#[test]
fn every_cut_while_repartitioning_leaves_exactly_one_new_leg() {
    use keeper_engine::{Status, Write};
    for cut in 0..=6 {
        let (dir, mut run) = on_disk(&params(), "140");
        let now = START + 10_000;
        run.run_until(now).unwrap();
        run.venue.mark("ETH", number("125"), now);
        run.engine.reconnect();
        if cut > 0 {
            run.venue.reconcile(&mut run.engine, "grid", now).unwrap();
        }
        if cut > 1 {
            let request = run.engine.next_request(now).unwrap().unwrap();
            assert!(matches!(request.write, Write::Cancel { .. }));
            if cut > 2 {
                let answer = run.venue.send(&request, now);
                if cut > 3 {
                    run.engine.answered(now, request.id, answer).unwrap();
                }
            }
        }
        if cut > 4 {
            while let Some(report) = run.venue.next_report() {
                run.engine.handle("grid", now, report.payload).unwrap();
            }
            run.venue.reconcile(&mut run.engine, "grid", now).unwrap();
            if cut > 5 {
                let request = run.engine.next_request(now).unwrap().unwrap();
                assert!(matches!(request.write, Write::Place(_)));
                run.venue.send(&request, now);
            }
        }
        let run = restart(run, &dir);
        assert_eq!(
            run.engine.deployment("grid").unwrap().status(),
            Status::Running,
            "cut {cut}: {:?}",
            run.engine.ledger("grid").unwrap().pause()
        );
        assert_eq!(run.venue.arrived().len(), 5, "cut {cut}");
        assert_eq!(run.venue.open_orders().count(), 6, "cut {cut}");
        assert_eq!(
            run.venue
                .sent()
                .iter()
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            run.venue.sent().len()
        );
        assert!(!run.engine.recovering("grid"));
        run.engine
            .deployment("grid")
            .unwrap()
            .verify(run.engine.store())
            .unwrap();
    }
}
