//! Testnet observations and their provenance are in data/stops.{json,md}.

use keeper_engine::simulation::{Fees, SimulatedVenue};
use keeper_engine::{Answer, Request, Write};
use keeper_events::{
    AttachedStop, Candle, CandleInterval, Decimal, EventPayload, LimitOrder, MarketClass,
    MarketInfo, OrderKind, PlaceOrder, Side, TimeInForce, TriggerDirection, TriggerOrder,
};
use keeper_hyperliquid::{Cloid, HexBytes};
use serde_json::{Value, json};

fn vector(name: &str) -> (Value, Value) {
    let data: Value = serde_json::from_str(include_str!("data/stops.json")).unwrap();
    let case = data["vectors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["case"] == name)
        .unwrap();
    (case["input"].clone(), case["observed"].clone())
}

fn number(value: &Value) -> Decimal {
    value.as_str().unwrap().parse().unwrap()
}

fn id(key: &str) -> Cloid {
    let mut id = [0; 16];
    id[..key.len()].copy_from_slice(key.as_bytes());
    HexBytes(id)
}

enum Role<'a> {
    Entry,
    Protected(&'a Value),
    Close,
}

struct Exchange {
    venue: SimulatedVenue,
    market: String,
    now: u64,
}

impl Exchange {
    fn new(market: &str, price: &str) -> Self {
        let info = MarketInfo {
            market: market.into(),
            class: MarketClass::Perp,
            size_decimals: if market == "ADA" { 0 } else { 2 },
            max_leverage: Some(10),
            mark_price: None,
        };
        let mut exchange = Self {
            venue: SimulatedVenue::new(vec![info], Fees::default()),
            market: market.into(),
            now: 1,
        };
        exchange.candle(price);
        exchange
    }

    fn candle(&mut self, price: &str) {
        let price = price.parse().unwrap();
        self.venue.candle(&Candle {
            market: self.market.clone(),
            interval: CandleInterval::M1,
            open_time: self.now,
            close_time: self.now + 59_999,
            open: price,
            high: price,
            low: price,
            close: price,
            volume: Decimal::ONE,
            trades: 1,
        });
        self.now += 60_000;
    }

    fn send(&mut self, key: &str, write: Write) -> Answer {
        let attached_cloid = match &write {
            Write::Place(order) => order
                .attached_stop
                .as_ref()
                .map(|stop| id(stop.key.as_str())),
            _ => None,
        };
        self.now += 1;
        self.venue.send(
            &Request {
                id: id(key),
                attached_cloid,
                write,
                nonce: self.now,
                submitted_at: self.now,
            },
            self.now,
        )
    }

    fn limit(
        &mut self,
        key: &str,
        side: Side,
        size: &Value,
        price: &str,
        tif: TimeInForce,
        role: Role<'_>,
    ) -> Answer {
        let order = PlaceOrder {
            key: key.parse().unwrap(),
            market: self.market.clone(),
            side,
            size: number(size),
            kind: OrderKind::Limit(LimitOrder {
                price: price.parse().unwrap(),
                time_in_force: tif,
            }),
            reduce_only: matches!(role, Role::Close),
            attached_stop: match role {
                Role::Protected(trigger) => Some(AttachedStop {
                    key: format!("{key}-stop").parse().unwrap(),
                    trigger_price: number(trigger),
                }),
                Role::Entry | Role::Close => None,
            },
        };
        self.send(key, Write::Place(order))
    }

    fn long(&mut self, size: &Value) {
        assert_eq!(
            self.limit("long", Side::Buy, size, "10", TimeInForce::Ioc, Role::Entry),
            Answer::Accepted
        );
    }

    fn stop(&mut self, key: &str, size: &Value, trigger: &Value) {
        let order = PlaceOrder {
            key: key.parse().unwrap(),
            market: self.market.clone(),
            side: Side::Sell,
            size: number(size),
            kind: OrderKind::Trigger(TriggerOrder {
                trigger_price: number(trigger),
                direction: TriggerDirection::StopLoss,
                position_level: number(size).is_zero(),
                limit_price: None,
            }),
            reduce_only: true,
            attached_stop: None,
        };
        assert_eq!(self.send(key, Write::Place(order)), Answer::Accepted);
    }

    fn mark(&mut self, price: &Value) {
        self.now += 1;
        self.venue.mark(&self.market, number(price), self.now);
    }

    fn position(&self) -> String {
        self.venue.position(&self.market).normalize().to_string()
    }

    fn status(&mut self, key: &str) -> String {
        self.venue.reconnect();
        let mut status = String::new();
        while let Some(report) = self.venue.next_report() {
            if report.order == id(key)
                && let EventPayload::OrderUpdate(update) = report.payload
            {
                assert_eq!(update.order.as_str(), key);
                status = update.detail;
            }
        }
        status
    }

    fn filled(&mut self, key: &str) -> String {
        self.venue.reconnect();
        let mut size = Decimal::ZERO;
        while let Some(report) = self.venue.next_report() {
            if report.order == id(key)
                && let EventPayload::Fill(fill) = report.payload
            {
                assert_eq!(fill.order.as_str(), key);
                size += fill.size;
            }
        }
        size.normalize().to_string()
    }
}

// Grid FINDINGS §6, residue. A full close bypasses the minimum for either kind.
#[test]
fn dust_can_be_closed_in_full() {
    for (name, size) in [
        ("full_fixed_below_minimum", "fixedStop"),
        ("position_below_minimum", "positionStop"),
    ] {
        let (input, expected) = vector(name);
        let mut exchange = Exchange::new("ADA", "0.14");
        exchange.venue.limit_next_fill_to(number(&input["long"]));
        exchange.long(&json!("101"));
        exchange.stop("stop", &input[size], &input["trigger"]);
        exchange.mark(&input["trigger"]);
        assert_eq!(
            json!({
                "stop": exchange.status("stop"),
                "closed": exchange.filled("stop"),
                "long": exchange.position(),
            }),
            expected
        );
    }
}

// Tiered take-profit FINDINGS, minimum notional at trigger, dust.
// Exercise the same threshold on a stop, reversing the trigger direction.
#[test]
fn partial_fixed_minimum() {
    let (input, expected) = vector("partial_fixed_minimum");
    let mut exchange = Exchange::new(input["asset"].as_str().unwrap(), "7");
    exchange.long(&input["long"]);
    exchange.stop("stop", &input["fixedTakeProfit"], &input["trigger"]);
    let before = exchange.status("stop");
    exchange.mark(&input["trigger"]);
    assert_eq!(
        json!({
            "beforeTrigger": before,
            "afterTrigger": exchange.status("stop"),
            "filled": exchange.filled("stop"),
            "long": exchange.position(),
        }),
        expected
    );
}

// Grid FINDINGS §6, backstop. The position-level stop follows subsequent trades.
#[test]
fn layered_stops() {
    let (input, expected) = vector("layered_stops");
    let mut exchange = Exchange::new("ADA", "0.14");
    exchange.long(&input["fixedStops"][0]);
    exchange.stop("first", &input["positionStop"], &input["trigger"]);
    for (i, size) in input["fixedStops"].as_array().unwrap().iter().enumerate() {
        exchange.stop(&format!("fixed{i}"), size, &input["trigger"]);
    }
    let open = exchange.venue.open_orders().count();
    exchange.stop(
        "backstop",
        &input["positionStop"],
        &input["additionalPositionStopTrigger"],
    );
    assert_eq!(
        exchange.limit(
            "more",
            Side::Buy,
            &json!("202"),
            "0.15",
            TimeInForce::Ioc,
            Role::Entry
        ),
        Answer::Accepted
    );
    assert_eq!(exchange.position(), input["long"]);
    exchange.mark(&input["additionalPositionStopTrigger"]);
    for key in ["first", "fixed0", "fixed1", "fixed2"] {
        assert_eq!(exchange.status(key), expected["otherStops"]);
    }
    assert_eq!(open, expected["openBeforeAdditionalStop"]);
    assert_eq!(exchange.status("backstop"), expected["additionalStop"]);
    assert_eq!(exchange.filled("backstop"), expected["closed"]);
    assert_eq!(exchange.venue.open_orders().count(), expected["openAfter"]);
}

// Grid FINDINGS §1, excess. Older stops can overbook the remaining position.
#[test]
fn excess_stops() {
    let (input, expected) = vector("excess_stops");
    let mut exchange = Exchange::new("ADA", "0.14");
    exchange.long(&input["long"]);
    for (i, size) in input["fixedStops"].as_array().unwrap().iter().enumerate() {
        exchange.stop(&format!("fixed{i}"), size, &json!("0.11213"));
    }
    assert_eq!(
        exchange.limit(
            "reduce",
            Side::Sell,
            &input["reduceBy"],
            "0.13",
            TimeInForce::Ioc,
            Role::Close
        ),
        Answer::Accepted
    );
    assert_eq!(
        exchange.venue.open_orders().count(),
        expected["openFixedStopsAfterReduction"]
    );
    for (i, size) in input["additionalStops"]
        .as_array()
        .unwrap()
        .iter()
        .enumerate()
    {
        exchange.stop(&format!("new{i}"), size, &input["trigger"]);
    }
    exchange.mark(&input["trigger"]);
    for key in ["fixed0", "fixed1", "fixed2"] {
        assert_eq!(exchange.status(key), expected["originalStops"]);
    }
    assert_eq!(
        json!([exchange.status("new0"), exchange.status("new1")]),
        expected["additionalStops"]
    );
    assert_eq!(exchange.position(), expected["long"]);
}

// Grid FINDINGS §3, closeLegs and excess. Only the sum of newer limits
// counts towards replacing an older one, regardless of price.
#[test]
fn closing_limits() {
    for name in [
        "equal_limits",
        "replace_limit",
        "overlapping_limits",
        "reduce_with_limits",
    ] {
        let (input, expected) = vector(name);
        let mut exchange = Exchange::new("ADA", "0.125");
        exchange.long(&input["long"]);
        let mut keys = Vec::new();
        for (i, size) in input["sellLimits"].as_array().unwrap().iter().enumerate() {
            let key = format!("limit{i}");
            let price = input["prices"][i].as_str().unwrap();
            assert_eq!(
                exchange.limit(&key, Side::Sell, size, price, TimeInForce::Gtc, Role::Close),
                Answer::Accepted
            );
            keys.push(key);
        }
        if name == "reduce_with_limits" {
            for (size, statuses) in [("reduceBy", "afterReduction"), ("thenClose", "afterFlat")] {
                assert_eq!(
                    exchange.limit(
                        size,
                        Side::Sell,
                        &input[size],
                        "0.12",
                        TimeInForce::Ioc,
                        Role::Close
                    ),
                    Answer::Accepted
                );
                assert_eq!(
                    json!([exchange.status("limit0"), exchange.status("limit1")]),
                    expected[statuses]
                );
            }
        } else {
            let statuses: Vec<_> = keys.iter().map(|key| exchange.status(key)).collect();
            assert_eq!(json!(statuses), expected["limits"], "{name}");
        }
    }
}

// Grid FINDINGS §3, closeLegs.
#[test]
fn small_limit() {
    let (input, expected) = vector("small_limit");
    let mut exchange = Exchange::new("ADA", "0.125");
    exchange.long(&input["long"]);
    let answer = exchange.limit(
        "limit",
        Side::Sell,
        &input["sellLimit"],
        input["price"].as_str().unwrap(),
        TimeInForce::Gtc,
        Role::Close,
    );
    let Answer::Rejected { code, .. } = answer else {
        panic!("{answer:?}")
    };
    assert_eq!(code, expected["limit"]);
    assert_eq!(exchange.venue.open_orders().count(), expected["openOrders"]);
}

// Grid FINDINGS §6, residue. The own maker and its child are canceled together.
#[test]
fn self_trade() {
    let (input, expected) = vector("self_trade");
    let mut exchange = Exchange::new("ADA", "0.125");
    exchange
        .venue
        .limit_next_fill_to(number(&input["parentFill"]));
    assert_eq!(
        exchange.limit(
            "entry",
            Side::Buy,
            &input["buy"],
            "0.13",
            TimeInForce::Gtc,
            Role::Protected(&json!("0.11"))
        ),
        Answer::Accepted
    );
    assert_eq!(
        exchange
            .venue
            .open_orders()
            .next()
            .unwrap()
            .size
            .to_string(),
        input["remaining"]
    );
    exchange.limit(
        "close",
        Side::Sell,
        &input["ownReduceOnlyIocSell"],
        "0.13",
        TimeInForce::Ioc,
        Role::Close,
    );
    assert_eq!(
        json!({
            "parent": exchange.status("entry"),
            "child": exchange.status("entry-stop"),
            "long": exchange.position(),
        }),
        expected
    );
}

// Grid FINDINGS §1, attached. Both legs are visible from submission.
#[test]
fn resting_pair() {
    let (input, expected) = vector("resting_pair");
    let mut exchange = Exchange::new("ADA", "0.125");
    assert_eq!(
        exchange.limit(
            "entry",
            Side::Buy,
            &input["buy"],
            input["limit"].as_str().unwrap(),
            TimeInForce::Gtc,
            Role::Protected(&input["trigger"])
        ),
        Answer::Accepted
    );
    let before = exchange.venue.open_orders().count();
    let child = exchange.venue.open_orders().nth(1).unwrap();
    assert_eq!(child.size.to_string(), input["stop"]);
    assert!(child.reduce_only && child.side == Side::Sell);
    let status = exchange.status("entry-stop");
    exchange.candle("0.124");
    assert_eq!(
        json!({
            "openBeforeFill": before,
            "childStatusBeforeFill": status,
            "childStatusAfterFill": exchange.status("entry-stop"),
            "openAfterFill": exchange.venue.open_orders().count(),
        }),
        json!({
            "openBeforeFill": expected["openBeforeFill"],
            "childStatusBeforeFill": expected["childStatusBeforeFill"],
            "childStatusAfterFill": expected["childStatusAfterFill"],
            "openAfterFill": expected["openAfterFill"],
        })
    );
    assert_eq!(exchange.status("entry"), "filled");
}

// Grid FINDINGS §1, live. The trigger is already satisfied during the first fill.
#[test]
fn partial_then_full() {
    let (input, expected) = vector("partial_then_full");
    let mut exchange = Exchange::new("ADA", "0.125");
    assert_eq!(
        exchange.limit(
            "entry",
            Side::Buy,
            &input["buy"],
            "0.124",
            TimeInForce::Gtc,
            Role::Protected(&input["trigger"])
        ),
        Answer::Accepted
    );
    exchange
        .venue
        .limit_next_fill_to(number(&input["fills"][0]));
    exchange.candle("0.123");
    exchange.mark(&input["trigger"]);
    let remaining = exchange
        .venue
        .open_orders()
        .next()
        .unwrap()
        .size
        .to_string();
    let first = exchange.status("entry-stop");
    let first_fill = exchange.filled("entry-stop");
    exchange
        .venue
        .limit_next_fill_to(number(&input["fills"][1]));
    exchange.candle("0.123");
    assert_eq!(
        json!({
            "stopAfterFirstFill": first,
            "stopFillAfterFirstFill": first_fill,
            "remainingParent": remaining,
            "stopAfterSecondFill": exchange.status("entry-stop"),
            "stopFillAfterSecondFill": exchange.filled("entry-stop"),
        }),
        expected
    );
}

// Grid FINDINGS §1, partialCancel and the zero run 2 summary.
#[test]
fn cancel_parent() {
    for name in ["cancel_partial", "cancel_unfilled"] {
        let (input, expected) = vector(name);
        let mut exchange = Exchange::new("ADA", "0.125");
        assert_eq!(
            exchange.limit(
                "entry",
                Side::Buy,
                &input["buy"],
                "0.124",
                TimeInForce::Gtc,
                Role::Protected(&json!("0.11"))
            ),
            Answer::Accepted
        );
        if !number(&input["fill"]).is_zero() {
            exchange.venue.limit_next_fill_to(number(&input["fill"]));
            exchange.candle("0.123");
            assert_eq!(exchange.position(), expected["residualFill"]);
        }
        assert_eq!(
            exchange.send(
                "cancel",
                Write::Cancel {
                    order: id("entry"),
                    key: "entry".parse().unwrap(),
                    market: "ADA".into(),
                }
            ),
            Answer::Accepted
        );
        assert_eq!(exchange.status("entry"), expected["parent"]);
        assert_eq!(exchange.status("entry-stop"), expected["child"]);
        assert_eq!(exchange.venue.open_orders().count(), 0);
        assert_eq!(exchange.position(), input["fill"]);
    }
}

// Grid FINDINGS §1, crossing. Immediate fills arm the child for either parent type.
#[test]
fn immediate_fill() {
    let (input, expected) = vector("immediate_fill");
    for tif in [TimeInForce::Gtc, TimeInForce::Ioc] {
        let mut exchange = Exchange::new("ADA", "0.125");
        assert_eq!(
            exchange.limit(
                "entry",
                Side::Buy,
                &input["buy"],
                "0.13",
                tif,
                Role::Protected(&input["trigger"])
            ),
            Answer::Accepted
        );
        assert_eq!(exchange.status("entry"), expected["submissionForEach"][0]);
        assert_eq!(exchange.status("entry-stop"), expected["child"]);
        exchange.mark(&input["trigger"]);
        assert_eq!(exchange.filled("entry-stop"), input["stop"]);
    }
}

// Grid FINDINGS §1, iocPartial. The stop is for the entire requested quantity.
#[test]
fn partial_ioc() {
    let (input, expected) = vector("partial_ioc");
    let mut exchange = Exchange::new("ADA", "0.13");
    exchange.long(&input["long"]);
    exchange
        .venue
        .limit_next_fill_to(number(&input["available"]));
    assert_eq!(
        exchange.limit(
            "entry",
            Side::Buy,
            &input["buy"],
            "0.14",
            TimeInForce::Ioc,
            Role::Protected(&input["trigger"])
        ),
        Answer::Accepted
    );
    assert_eq!(exchange.filled("entry"), expected["parentFill"]);
    assert_eq!(
        exchange
            .venue
            .open_orders()
            .next()
            .unwrap()
            .size
            .to_string(),
        input["stop"]
    );
    exchange.mark(&input["trigger"]);
    assert_eq!(exchange.filled("entry-stop"), expected["childFill"]);
    assert_eq!(exchange.position(), expected["long"]);
}

// Grid FINDINGS §§1–2, offline and offlineShort. A dormant stop survives flat.
#[test]
fn flat_then_reopen() {
    let (input, expected) = vector("flat_then_reopen");
    for (side, close, price, entry, exit, trigger, reentry) in [
        (
            Side::Buy,
            Side::Sell,
            "0.13",
            "0.12",
            "0.14",
            "0.125",
            "0.119",
        ),
        (
            Side::Sell,
            Side::Buy,
            "0.12",
            "0.13",
            "0.11",
            "0.125",
            "0.131",
        ),
    ] {
        let mut exchange = Exchange::new("ADA", "0.125");
        let first_stop = if side == Side::Buy { "0.10" } else { "0.15" };
        assert_eq!(
            exchange.limit(
                "first",
                side,
                &input["positionSize"],
                price,
                TimeInForce::Ioc,
                Role::Protected(&json!(first_stop))
            ),
            Answer::Accepted
        );
        assert_eq!(
            exchange.limit(
                "entry",
                side,
                &input["restingEntry"],
                entry,
                TimeInForce::Gtc,
                Role::Protected(&json!(trigger))
            ),
            Answer::Accepted
        );
        assert_eq!(
            exchange.limit(
                "exit",
                close,
                &input["closeFill"],
                exit,
                TimeInForce::Gtc,
                Role::Close
            ),
            Answer::Accepted
        );
        exchange.candle(if side == Side::Buy { "0.141" } else { "0.109" });
        assert_eq!(exchange.position(), "0");
        assert_eq!(
            json!({
                "activeStop": exchange.status("first-stop"),
                "restingEntry": exchange.status("entry"),
                "attachedStop": exchange.status("entry-stop"),
            }),
            expected["atFlat"]
        );
        exchange.candle(reentry);
        assert_eq!(
            json!({
                "entry": exchange.status("entry"),
                "attachedStop": exchange.status("entry-stop"),
                "closed": exchange.filled("entry-stop"),
                "positionSize": exchange.position(),
                "openOrders": exchange.venue.open_orders().count(),
            }),
            expected["afterReentry"]
        );
    }
}

#[test]
fn off_tick_stop_rejects_the_whole_pair_before_matching() {
    let mut exchange = Exchange::new("ADA", "0.125");
    let answer = exchange.limit(
        "entry",
        Side::Buy,
        &json!("100"),
        "0.13",
        TimeInForce::Ioc,
        Role::Protected(&json!("0.112345")),
    );
    assert!(matches!(answer, Answer::Rejected { code, .. } if code == "tick"));
    assert_eq!(exchange.position(), "0");
    assert_eq!(exchange.venue.open_orders().count(), 0);
}

#[test]
fn a_protected_entry_that_flattens_the_position_cancels_its_stop() {
    for (price, tif) in [("0.12", TimeInForce::Ioc), ("0.14", TimeInForce::Gtc)] {
        let mut exchange = Exchange::new("ADA", "0.125");
        exchange.long(&json!("100"));
        assert_eq!(
            exchange.limit(
                "entry",
                Side::Sell,
                &json!("100"),
                price,
                tif,
                Role::Protected(&json!("0.15")),
            ),
            Answer::Accepted
        );
        exchange.candle("0.141");
        assert_eq!(exchange.position(), "0");
        assert_eq!(
            exchange.status("entry-stop"),
            "reduceOnlyCanceled",
            "{tif:?}"
        );
        assert_eq!(exchange.venue.open_orders().count(), 0);
    }
}

#[test]
fn a_partial_fill_keeps_its_place_ahead_of_a_later_order() {
    let mut exchange = Exchange::new("ADA", "0.125");
    for (key, price) in [("first", "0.12"), ("second", "0.11")] {
        assert_eq!(
            exchange.limit(
                key,
                Side::Buy,
                &json!("100"),
                price,
                TimeInForce::Gtc,
                Role::Entry,
            ),
            Answer::Accepted
        );
    }
    for (depth, price) in [("40", "0.119"), ("20", "0.109")] {
        exchange.venue.limit_next_fill_to(depth.parse().unwrap());
        exchange.candle(price);
    }
    assert_eq!(exchange.filled("first"), "60");
    assert_eq!(exchange.filled("second"), "100");
}

#[test]
fn isolated_orders_reserve_margin_until_canceled() {
    let mut exchange = Exchange::new("ADA", "0.125");
    exchange.venue = exchange
        .venue
        .with_isolated_margin(number(&json!("89.431237")));
    assert_eq!(
        exchange.send(
            "leverage",
            Write::SetLeverage {
                market: "ADA".into(),
                leverage: 3
            }
        ),
        Answer::Accepted
    );
    let mut place = |key: &str| {
        exchange.limit(
            key,
            Side::Buy,
            &json!("1054"),
            "0.11453",
            TimeInForce::Gtc,
            Role::Protected(&json!("0.11")),
        )
    };
    assert_eq!(place("first"), Answer::Accepted);
    assert_eq!(place("second"), Answer::Accepted);
    for key in ["third", "fourth"] {
        assert_eq!(
            place(key),
            Answer::Rejected {
                code: "perpMarginRejected".into(),
                message: "Insufficient margin to place order.".into(),
            }
        );
    }
    assert_eq!(exchange.venue.open_orders().count(), 4);
    assert_eq!(
        exchange.venue.available().unwrap().round_dp(6).to_string(),
        "8.954824"
    );
    assert_eq!(
        exchange.send(
            "cancel",
            Write::Cancel {
                market: "ADA".into(),
                order: id("first"),
                key: "first".parse().unwrap()
            }
        ),
        Answer::Accepted
    );
    // The observed 49.193031 differs by one unit of display precision.
    // Keep the exact starting balance and the unrounded reservation.
    assert_eq!(
        exchange.venue.available().unwrap().round_dp(6).to_string(),
        "49.193030"
    );
}

#[test]
fn a_partial_fill_keeps_only_the_unfilled_reservation() {
    let mut exchange = Exchange::new("ADA", "0.125");
    exchange.venue = exchange.venue.with_isolated_margin(number(&json!("12.4")));
    assert_eq!(
        exchange.limit(
            "buy",
            Side::Buy,
            &json!("100"),
            "0.124",
            TimeInForce::Gtc,
            Role::Entry
        ),
        Answer::Accepted
    );
    exchange.venue.limit_next_fill_to(number(&json!("40")));
    exchange.candle("0.123");
    assert_eq!(exchange.venue.available(), Some(Decimal::ZERO));
    assert_eq!(
        exchange
            .venue
            .isolated_margin("ADA")
            .unwrap()
            .normalize()
            .to_string(),
        "4.959256"
    );
    assert_eq!(
        exchange.send(
            "cancel",
            Write::Cancel {
                order: id("buy"),
                key: "buy".parse().unwrap(),
                market: "ADA".into()
            }
        ),
        Answer::Accepted
    );
    assert_eq!(exchange.venue.available(), Some(number(&json!("7.44"))));
    exchange.candle("0.13");
    assert_eq!(
        exchange.limit(
            "close",
            Side::Sell,
            &json!("40"),
            "0.25",
            TimeInForce::Gtc,
            Role::Close
        ),
        Answer::Accepted
    );
    exchange.candle("0.26");
    assert_eq!(
        exchange.venue.available(),
        Some(number(&json!("17.437756")))
    );
}

#[test]
fn margin_checks_cover_changes_and_taker_short_prices() {
    let mut exchange = Exchange::new("ADA", "0.125");
    exchange.venue = exchange.venue.with_isolated_margin(number(&json!("12")));
    assert_eq!(
        exchange.limit(
            "old",
            Side::Buy,
            &json!("100"),
            "0.119",
            TimeInForce::Gtc,
            Role::Entry
        ),
        Answer::Accepted
    );
    let mut to = exchange.venue.open_orders().next().unwrap().clone();
    to.size = number(&json!("102"));
    let rejected = Answer::Rejected {
        code: "perpMarginRejected".into(),
        message: "Insufficient margin to place order.".into(),
    };
    assert_eq!(
        exchange.send(
            "bigger",
            Write::Modify {
                order: id("old"),
                to: to.clone()
            }
        ),
        rejected
    );
    assert_eq!(exchange.venue.available(), Some(number(&json!("0.1"))));
    to.size = number(&json!("101"));
    let OrderKind::Limit(limit) = &mut to.kind else {
        unreachable!()
    };
    limit.price = number(&json!("0.1188"));
    assert_eq!(
        exchange.send(
            "smaller",
            Write::Modify {
                order: id("old"),
                to
            }
        ),
        Answer::Accepted
    );
    assert_eq!(exchange.venue.available(), Some(number(&json!("0.0012"))));
    assert_eq!(
        exchange.limit(
            "short",
            Side::Sell,
            &json!("100"),
            "0.119",
            TimeInForce::Ioc,
            Role::Entry
        ),
        rejected
    );
    assert_eq!(exchange.venue.position("ADA"), Decimal::ZERO);
    assert_eq!(exchange.venue.open_orders().count(), 1);
}

#[test]
fn a_taker_short_needs_margin_for_the_actual_fill() {
    let mut exchange = Exchange::new("ADA", "0.125");
    exchange.venue = exchange.venue.with_isolated_margin(number(&json!("12")));
    assert_eq!(
        exchange.limit(
            "short",
            Side::Sell,
            &json!("100"),
            "0.119",
            TimeInForce::Ioc,
            Role::Entry
        ),
        Answer::Rejected {
            code: "perpMarginRejected".into(),
            message: "Insufficient margin to place order.".into()
        }
    );
    assert_eq!(exchange.venue.position("ADA"), Decimal::ZERO);
    assert_eq!(exchange.venue.available(), Some(number(&json!("12"))));
}
