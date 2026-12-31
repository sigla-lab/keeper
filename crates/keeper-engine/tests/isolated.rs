//! First trades from three archived backtests. See data/isolated.md.

use keeper_engine::simulation::{Fees, SimulatedVenue};
use keeper_engine::{Answer, Request, Write};
use keeper_events::{
    Decimal, EventPayload, LimitOrder, MarketClass, MarketInfo, OrderKind, PlaceOrder, Side,
    TimeInForce, decimal,
};
use keeper_hyperliquid::HexBytes;
use serde_json::Value;

fn number(value: &Value) -> Decimal {
    decimal::parse(value.as_str().unwrap()).unwrap()
}

fn send(venue: &mut SimulatedVenue, id: u8, write: Write, time: u64) {
    let request = Request {
        id: HexBytes([id; 16]),
        attached_cloid: None,
        write,
        submitted_at: time,
        nonce: time,
    };
    assert_eq!(venue.send(&request, time), Answer::Accepted);
}

fn order(side: Side, size: Decimal, price: Decimal, close: bool) -> Write {
    Write::Place(PlaceOrder {
        key: if close { "exit" } else { "entry" }.parse().unwrap(),
        market: "BTC".into(),
        side,
        size,
        kind: OrderKind::Limit(LimitOrder {
            price,
            time_in_force: TimeInForce::Gtc,
        }),
        reduce_only: close,
        attached_stop: None,
    })
}

#[test]
fn first_trades_match_the_archived_backtests() {
    let data: Value = serde_json::from_str(include_str!("data/isolated.json")).unwrap();
    for case in data["vectors"].as_array().unwrap() {
        let input = &case["input"];
        let expected = &case["expected"];
        let entry = number(&input["entry_price"]);
        let size = number(&input["signed_size"]);
        let initial = number(&input["initial_equity"]);
        let rate = number(&input["hl_fee_rate"]) + number(&input["builder_fee_rate"]);
        let info = MarketInfo {
            market: "BTC".into(),
            class: MarketClass::Perp,
            size_decimals: input["size_decimals"].as_u64().unwrap().try_into().unwrap(),
            max_leverage: Some(40),
            mark_price: None,
        };
        let mut venue = SimulatedVenue::new(
            vec![info],
            Fees {
                maker: rate,
                taker: rate,
            },
        )
        .with_isolated_margin(initial)
        .with_exact_fees();
        let tiers = input["margin_tiers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tier| {
                (
                    number(&tier[0]),
                    tier[1].as_u64().unwrap().try_into().unwrap(),
                )
            })
            .collect::<Vec<_>>();
        venue.set_margin_tiers("BTC", &tiers).unwrap();
        let time = input["funding"][0][0].as_u64().unwrap();
        let leverage = input["leverage"].as_u64().unwrap().try_into().unwrap();
        send(
            &mut venue,
            1,
            Write::SetLeverage {
                market: "BTC".into(),
                leverage,
            },
            time,
        );
        let (open, close) = if size > Decimal::ZERO {
            (Side::Buy, Side::Sell)
        } else {
            (Side::Sell, Side::Buy)
        };
        send(&mut venue, 2, order(open, size.abs(), entry, false), time);
        assert_eq!(
            (initial - venue.available().unwrap()).round_dp(20),
            number(&expected["initial_margin"])
        );
        let candle = |price: Decimal, time: u64| keeper_events::Candle {
            market: "BTC".into(),
            interval: keeper_events::CandleInterval::M1,
            open_time: time,
            close_time: time,
            open: price,
            high: price,
            low: price,
            close: price,
            volume: Decimal::ONE,
            trades: 1,
        };
        venue.candle(&candle(
            if open == Side::Buy {
                entry - Decimal::ONE
            } else {
                entry + Decimal::ONE
            },
            time,
        ));
        assert_eq!(venue.position("BTC"), size);
        assert_eq!(
            venue.available().unwrap().round_dp(20),
            number(&expected["outside_balance"])
        );
        assert_eq!(
            venue.isolated_margin("BTC").unwrap().round_dp(20),
            number(&expected["isolated_margin_after_entry"])
        );
        assert_eq!(
            venue.maintenance_margin("BTC", entry).unwrap(),
            number(&expected["maintenance_at_entry"])
        );

        let payments = input["funding"]
            .as_array()
            .unwrap()
            .iter()
            .map(|row| {
                let payment = venue
                    .funding(
                        "BTC",
                        row[0].as_u64().unwrap(),
                        number(&row[1]),
                        number(&row[2]),
                    )
                    .unwrap();
                assert_eq!(payment.position_size, size);
                payment.amount
            })
            .collect::<Vec<_>>();
        assert_eq!(
            payments.len() as u64,
            expected["funding_count"].as_u64().unwrap()
        );
        assert_eq!(payments[0], number(&expected["first_funding"]));
        assert_eq!(*payments.last().unwrap(), number(&expected["last_funding"]));
        let funding = payments.iter().sum::<Decimal>();
        assert_eq!(funding, number(&expected["funding_total"]));
        assert_eq!(
            venue.isolated_margin("BTC").unwrap().round_dp(20),
            number(&expected["isolated_margin_before_exit"])
        );
        // C has recurring thirds. The archive rounds intermediate divisions
        // to 20 places, while the venue carries the full Decimal precision.
        let threshold = venue.liquidation_price("BTC").unwrap().round_dp(20);
        let archived = number(&expected["liquidation_threshold_20dp"]);
        let difference = if case["id"] == "C" {
            Decimal::new(-4, 20)
        } else {
            Decimal::ZERO
        };
        assert_eq!(threshold - archived, difference);
        let tick = |price: Decimal| {
            if size.is_sign_positive() {
                price.floor()
            } else {
                price.ceil()
            }
        };
        assert_eq!(
            decimal::text(tick(threshold)),
            decimal::text(tick(archived))
        );

        let exit_time = input["funding"].as_array().unwrap().last().unwrap()[0]
            .as_u64()
            .unwrap()
            + 1;
        if expected["exit_trigger"] == "liquidation" {
            venue.mark("BTC", number(&input["mark_probes"][0]), exit_time);
            assert_eq!(venue.position("BTC"), size);
            venue.mark("BTC", number(&input["mark_probes"][1]), exit_time + 1);
        } else {
            let price = number(&expected["exit_price"]);
            venue.candle(&candle(price, exit_time));
            send(
                &mut venue,
                3,
                order(close, size.abs(), price + Decimal::ONE, true),
                exit_time,
            );
        }
        assert_eq!(
            decimal::text(venue.position("BTC")),
            expected["position_after_exit"]
        );
        let mut fees = Decimal::ZERO;
        let mut gross = Decimal::ZERO;
        let mut forfeited = Decimal::ZERO;
        let mut exit = None;
        while let Some(report) = venue.next_report() {
            match report.payload {
                EventPayload::Fill(fill) => {
                    fees += fill.fee;
                    if fill.side == close {
                        gross = fill.closed_pnl;
                        exit = Some((fill.side, fill.size, fill.price, fill.fee));
                    } else {
                        assert_eq!(
                            fill.fee,
                            number(&expected["entry_hl_fee"])
                                + number(&expected["entry_builder_fee"])
                        );
                    }
                }
                EventPayload::Liquidation(event) => {
                    gross = event.gross_pnl;
                    forfeited = event.forfeited_margin;
                    exit = Some((event.side, event.size, event.price, Decimal::ZERO));
                }
                _ => {}
            }
        }
        let (side, closed, price, fee) = exit.unwrap();
        assert_eq!(side, close);
        assert_eq!(decimal::text(closed), expected["exit_size"]);
        assert_eq!(decimal::text(price), expected["exit_price"]);
        assert_eq!(
            fee,
            number(&expected["exit_hl_fee"]) + number(&expected["exit_builder_fee"])
        );
        assert_eq!(gross, number(&expected["gross_pnl"]));
        assert_eq!(forfeited, number(&expected["forfeited_margin"]));
        assert_eq!(
            gross - fees + funding - forfeited,
            number(&expected["net_pnl"])
        );
        assert_eq!(
            venue.available().unwrap(),
            number(&expected["equity_after_exit"])
        );
        if case["id"] == "B" {
            // The next archived position fits in the cash outside the old one.
            let next_size = decimal::parse("0.10103").unwrap();
            let price = decimal::parse("96506").unwrap();
            venue.candle(&candle(price, exit_time + 2));
            send(
                &mut venue,
                4,
                order(Side::Buy, next_size, price + Decimal::ONE, false),
                exit_time + 3,
            );
            assert_eq!(venue.position("BTC"), next_size);
        }
    }
}

fn zero_fee_account(mark: &str) -> SimulatedVenue {
    let market = |name: &str| MarketInfo {
        market: name.into(),
        class: MarketClass::Perp,
        size_decimals: 5,
        max_leverage: Some(40),
        mark_price: Some(mark.parse().unwrap()),
    };
    let mut venue = SimulatedVenue::new(
        vec![market("BTC"), market("ETH")],
        Fees {
            maker: Decimal::ZERO,
            taker: Decimal::ZERO,
        },
    )
    .with_isolated_margin("100000".parse().unwrap());
    send(
        &mut venue,
        1,
        Write::SetLeverage {
            market: "BTC".into(),
            leverage: 2,
        },
        1,
    );
    send(
        &mut venue,
        2,
        order(Side::Buy, Decimal::ONE, "80000".parse().unwrap(), false),
        2,
    );
    venue
}

#[test]
fn equality_and_gaps_clear_only_active_protection_in_the_liquidated_market() {
    use keeper_events::{AttachedStop, TriggerDirection, TriggerOrder};
    for (price, forfeited) in [("40000", "500"), ("39000", "-500")] {
        let mut venue = zero_fee_account("79000");
        let stop = |market: &str, key: &str| {
            Write::Place(PlaceOrder {
                key: key.parse().unwrap(),
                market: market.into(),
                side: Side::Sell,
                size: Decimal::ZERO,
                kind: OrderKind::Trigger(TriggerOrder {
                    trigger_price: "40000".parse().unwrap(),
                    direction: TriggerDirection::StopLoss,
                    position_level: true,
                    limit_price: None,
                }),
                reduce_only: true,
                attached_stop: None,
            })
        };
        send(&mut venue, 3, stop("BTC", "guard"), 3);
        send(&mut venue, 4, stop("ETH", "other"), 4);
        let Write::Place(mut parent) =
            order(Side::Buy, Decimal::ONE, "35000".parse().unwrap(), false)
        else {
            unreachable!()
        };
        parent.key = "pending".parse().unwrap();
        parent.attached_stop = Some(AttachedStop {
            key: "child".parse().unwrap(),
            trigger_price: "34000".parse().unwrap(),
        });
        assert_eq!(
            venue.send(
                &Request {
                    id: HexBytes([5; 16]),
                    attached_cloid: Some(HexBytes([6; 16])),
                    write: Write::Place(parent),
                    submitted_at: 5,
                    nonce: 5,
                },
                5
            ),
            Answer::Accepted
        );
        assert_eq!(
            venue
                .liquidation_price("BTC")
                .unwrap()
                .normalize()
                .to_string(),
            "40000"
        );
        venue.mark("BTC", "40000.01".parse().unwrap(), 6);
        assert_eq!(venue.position("BTC"), Decimal::ONE);
        venue.mark("BTC", price.parse().unwrap(), 7);
        assert_eq!(venue.position("BTC"), Decimal::ZERO);
        assert_eq!(venue.available().unwrap().normalize().to_string(), "43000");
        assert_eq!(
            venue
                .open_orders()
                .map(|order| order.key.as_str())
                .collect::<Vec<_>>(),
            ["other", "pending", "child"]
        );
        let mut exits = Vec::new();
        while let Some(report) = venue.next_report() {
            if let EventPayload::Liquidation(exit) = report.payload {
                exits.push(decimal::text(exit.forfeited_margin));
            }
        }
        assert_eq!(exits, [forfeited]);
        assert!(
            venue
                .funding("BTC", 8, Decimal::ONE, Decimal::ONE)
                .is_none()
        );
    }
}

#[test]
fn liquidation_uses_the_tier_at_the_threshold() {
    let mut venue = zero_fee_account("79000");
    let tiers = [(Decimal::ZERO, 40), ("50000".parse().unwrap(), 20)];
    venue.set_margin_tiers("BTC", &tiers).unwrap();
    assert_eq!(
        venue
            .maintenance_margin("BTC", "79000".parse().unwrap())
            .unwrap()
            .normalize()
            .to_string(),
        "1350"
    );
    assert_eq!(
        venue
            .liquidation_price("BTC")
            .unwrap()
            .normalize()
            .to_string(),
        "40000"
    );
    assert!(
        venue
            .set_margin_tiers("BTC", &[(Decimal::ZERO, 40), (Decimal::ZERO, 10)])
            .is_err()
    );
    assert!(
        venue
            .set_margin_tiers("BTC", &[(Decimal::ZERO, 40), (Decimal::ONE, 0)])
            .is_err()
    );
    assert_eq!(
        venue
            .maintenance_margin("BTC", "79000".parse().unwrap())
            .unwrap()
            .normalize()
            .to_string(),
        "1350"
    );
}

#[test]
fn leverage_changes_reprice_positions_and_resting_orders_atomically() {
    let mut venue = zero_fee_account("79000");
    send(
        &mut venue,
        3,
        order(Side::Buy, Decimal::ONE, "60000".parse().unwrap(), false),
        3,
    );
    let change = |id, leverage| Request {
        id: HexBytes([id; 16]),
        attached_cloid: None,
        write: Write::SetLeverage {
            market: "BTC".into(),
            leverage,
        },
        submitted_at: 4,
        nonce: 4,
    };
    assert_eq!(venue.available().unwrap().normalize().to_string(), "30500");
    assert!(matches!(
        venue.send(&change(4, 1), 4),
        Answer::Rejected { .. }
    ));
    assert_eq!(venue.available().unwrap().normalize().to_string(), "30500");
    assert_eq!(
        venue
            .isolated_margin("BTC")
            .unwrap()
            .normalize()
            .to_string(),
        "39500"
    );
    assert_eq!(venue.send(&change(5, 4), 5), Answer::Accepted);
    assert_eq!(venue.available().unwrap().normalize().to_string(), "65250");
    assert_eq!(
        venue
            .isolated_margin("BTC")
            .unwrap()
            .normalize()
            .to_string(),
        "19750"
    );
}

#[test]
fn only_a_full_reduce_only_ioc_can_close_below_the_minimum() {
    for (size, close, tif, allowed) in [
        ("0.05", true, TimeInForce::Ioc, true),
        ("0.04", true, TimeInForce::Ioc, false),
        ("0.05", true, TimeInForce::Gtc, false),
        ("0.05", false, TimeInForce::Ioc, false),
    ] {
        let mut venue = zero_fee_account("100");
        send(
            &mut venue,
            3,
            order(Side::Sell, "0.95".parse().unwrap(), Decimal::from(99), true),
            3,
        );
        assert_eq!(venue.position("BTC"), "0.05".parse().unwrap());
        let mut write = order(Side::Sell, size.parse().unwrap(), Decimal::from(99), close);
        let Write::Place(PlaceOrder {
            kind: OrderKind::Limit(limit),
            ..
        }) = &mut write
        else {
            unreachable!()
        };
        limit.time_in_force = tif;
        let answer = venue.send(
            &Request {
                id: HexBytes([4; 16]),
                attached_cloid: None,
                write,
                submitted_at: 4,
                nonce: 4,
            },
            4,
        );
        assert_eq!(answer == Answer::Accepted, allowed);
        assert_eq!(venue.position("BTC").is_zero(), allowed);
    }
}
