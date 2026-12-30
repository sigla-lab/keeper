//! Turns the engine's writes into actions of Hyperliquid.

use keeper_engine::{Request, Write};
use keeper_events::{
    Decimal, OrderKind, PlaceOrder, Side, TimeInForce, Timestamp, TriggerDirection,
};
use keeper_hyperliquid::{
    Action, Builder, CancelByCloid, Cloid, Grouping, Order, OrderType, Tif, Tpsl, WireDecimal,
};
use rust_decimal::RoundingStrategy;

/// How long after it was handed out Hyperliquid still accepts a request that opens
/// something.
///
/// Twice the time the client waits for an answer. A longer time would only make it
/// take longer to know that a lost request is not coming any more. A shorter one
/// could refuse good orders, since clocks may differ by
/// [`MAX_SKEW_MS`](crate::MAX_SKEW_MS) and a request can wait in the queue.
pub const OPENING_LIFETIME_MS: u64 = 30_000;

/// The `expiresAfter` of a request. `None` for everything that reduces risk: it
/// should rather come late than not at all, and Hyperliquid charges five times the
/// rate limit for an action that expired.
pub fn expires_after(request: &Request, lifetime: u64) -> Option<Timestamp> {
    (!request.write.reduces_risk()).then(|| request.submitted_at + lifetime)
}

/// Says why if there is no action for it. Nothing is sent then.
pub fn action(
    id: Cloid,
    write: &Write,
    attached_cloid: Option<Cloid>,
    market: (u32, u32),
    builder: Option<Builder>,
) -> Result<Action, String> {
    let asset = market.0;
    Ok(match write {
        Write::Place(terms) => {
            let mut orders = vec![order(id, terms, market)?];
            let grouping = match (terms.attached_order(), attached_cloid) {
                (Some(stop), Some(child)) if child != id => {
                    orders.push(order(child, &stop, market)?);
                    Grouping::NormalTpsl
                }
                (None, None) if matches!(&terms.kind, OrderKind::Trigger(t) if t.position_level) => {
                    Grouping::PositionTpsl
                }
                (None, None) => Grouping::Na,
                _ => return Err("an attached stop needs its own client order id".into()),
            };
            Action::Order {
                orders,
                grouping,
                builder,
            }
        }
        Write::Cancel { order, .. } => Action::CancelByCloid {
            cancels: vec![CancelByCloid {
                asset,
                cloid: *order,
            }],
            fast: false,
        },
        // Always isolated: a deployment must not be able to lose more than the
        // margin of its own position.
        Write::SetLeverage { leverage, .. } => Action::UpdateLeverage {
            asset,
            is_cross: false,
            leverage: *leverage,
        },
        // Hyperliquid replaces the order. The new one has the same client order id,
        // the end of the old one is reported under that id as well, and looking the
        // id up finds the old one. The ledger associates one venue id with each
        // key, so it cannot represent the replacement.
        Write::Modify { .. } => return Err("changing an order is not supported yet".into()),
    })
}

fn order(
    id: Cloid,
    terms: &PlaceOrder,
    (asset, size_decimals): (u32, u32),
) -> Result<Order, String> {
    let wire = |name: &str, value| {
        WireDecimal::try_from(value).map_err(|error| format!("the {name} {value} is {error}"))
    };
    let (price, order_type) = match &terms.kind {
        OrderKind::Limit(limit) => (
            limit.price,
            OrderType::Limit {
                tif: match limit.time_in_force {
                    TimeInForce::Gtc => Tif::Gtc,
                    TimeInForce::Ioc => Tif::Ioc,
                    TimeInForce::Alo => Tif::Alo,
                },
            },
        ),
        OrderKind::Trigger(stop) => {
            if !terms.reduce_only || stop.direction != TriggerDirection::StopLoss {
                return Err("only reduce-only stop losses are supported".into());
            }
            let price = match stop.limit_price {
                Some(price) => price,
                None => market_stop_price(stop.trigger_price, terms.side, size_decimals)?,
            };
            (
                price,
                OrderType::Trigger {
                    is_market: stop.limit_price.is_none(),
                    trigger_price: wire("trigger price", stop.trigger_price)?,
                    tpsl: Tpsl::Sl,
                },
            )
        }
    };
    Ok(Order {
        asset,
        is_buy: terms.side == Side::Buy,
        price: wire("price", price)?,
        size: wire("size", terms.size)?,
        reduce_only: terms.reduce_only,
        order_type,
        cloid: Some(id),
    })
}

/// A market stop has 10% slippage. Round outwards so the tick does not tighten it.
/// <https://hyperliquid.gitbook.io/hyperliquid-docs/trading/take-profit-and-stop-loss-orders-tp-sl>
/// <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/tick-and-lot-size>
fn market_stop_price(trigger: Decimal, side: Side, size_decimals: u32) -> Result<Decimal, String> {
    let (factor, rounding) = match side {
        Side::Buy => (Decimal::new(11, 1), RoundingStrategy::ToPositiveInfinity),
        Side::Sell => (Decimal::new(9, 1), RoundingStrategy::ToNegativeInfinity),
    };
    let decimals = 6u32
        .checked_sub(size_decimals)
        .ok_or("invalid perpetual size precision")?;
    trigger
        .checked_mul(factor)
        .and_then(|price| price.round_sf_with_strategy(5, rounding))
        .map(|price| price.round_dp_with_strategy(decimals, rounding))
        .filter(|price| *price > Decimal::ZERO)
        .ok_or_else(|| "the market stop price is outside the supported range".into())
}

#[cfg(test)]
mod tests {
    use keeper_events::{LimitOrder, TriggerOrder};
    use keeper_hyperliquid::HexBytes;
    use serde_json::json;

    use super::*;

    const ID: Cloid = HexBytes([7; 16]);

    fn place(reduce_only: bool) -> PlaceOrder {
        PlaceOrder {
            key: "buy".parse().unwrap(),
            market: "BTC".into(),
            side: Side::Buy,
            size: "0.00100".parse().unwrap(),
            kind: OrderKind::Limit(LimitOrder {
                price: "87500.0".parse().unwrap(),
                time_in_force: TimeInForce::Ioc,
            }),
            reduce_only,
            attached_stop: None,
        }
    }

    fn wire(write: &Write) -> serde_json::Value {
        let builder = Builder {
            address: HexBytes([1; 20]),
            fee: 50,
        };
        serde_json::to_value(action(ID, write, None, (3, 5), Some(builder)).unwrap()).unwrap()
    }

    #[test]
    fn writes_become_actions() {
        assert_eq!(
            wire(&Write::Place(place(false))),
            json!({
                "type": "order",
                "orders": [{
                    "a": 3, "b": true, "p": "87500", "s": "0.001", "r": false,
                    "t": { "limit": { "tif": "Ioc" } },
                    "c": "0x07070707070707070707070707070707",
                }],
                "grouping": "na",
                "builder": { "b": "0x0101010101010101010101010101010101010101", "f": 50 },
            })
        );
        assert_eq!(
            wire(&Write::Cancel {
                order: HexBytes([9; 16]),
                key: "buy".parse().unwrap(),
                market: "BTC".into(),
            }),
            json!({
                "type": "cancelByCloid",
                "cancels": [{ "asset": 3, "cloid": "0x09090909090909090909090909090909" }],
            })
        );
        assert_eq!(
            wire(&Write::SetLeverage {
                market: "BTC".into(),
                leverage: 1,
            }),
            json!({ "type": "updateLeverage", "asset": 3, "isCross": false, "leverage": 1 })
        );
    }

    #[test]
    fn attached_stop_has_its_own_id_and_the_full_size() {
        let mut parent = place(false);
        parent.attached_stop = Some(keeper_events::AttachedStop {
            key: "stop".parse().unwrap(),
            trigger_price: "80001".parse().unwrap(),
        });
        let child = HexBytes([9; 16]);
        let action = action(ID, &Write::Place(parent), Some(child), (3, 5), None).unwrap();
        let wire = serde_json::to_value(action).unwrap();
        assert_eq!(wire["grouping"], "normalTpsl");
        assert_eq!(wire["orders"][0]["c"], ID.to_string());
        assert_eq!(
            wire["orders"][1],
            json!({
                "a": 3, "b": false, "p": "72000", "s": "0.001", "r": true,
                "t": {"trigger": {"isMarket": true, "triggerPx": "80001", "tpsl": "sl"}},
                "c": child.to_string(),
            })
        );
    }

    #[test]
    fn position_stop_uses_zero_and_rounds_a_buy_up_to_the_tick() {
        let mut stop = place(true);
        stop.size = Decimal::ZERO;
        stop.kind = OrderKind::Trigger(TriggerOrder {
            trigger_price: "0.12345".parse().unwrap(),
            position_level: true,
            direction: TriggerDirection::StopLoss,
            limit_price: None,
        });
        let action = action(ID, &Write::Place(stop), None, (3, 1), None).unwrap();
        let wire = serde_json::to_value(action).unwrap();
        assert_eq!(wire["grouping"], "positionTpsl");
        assert_eq!(wire["orders"][0]["s"], "0");
        assert_eq!(wire["orders"][0]["p"], "0.1358");
    }

    #[test]
    fn what_cannot_be_sent_is_not() {
        let mut trigger = place(true);
        trigger.kind = OrderKind::Trigger(TriggerOrder {
            trigger_price: "1".parse().unwrap(),
            position_level: false,
            direction: TriggerDirection::TakeProfit,
            limit_price: None,
        });
        let mut fine = place(false);
        fine.size = "0.000000001".parse().unwrap();
        let modify = Write::Modify {
            order: ID,
            to: place(false),
        };
        let mut protected = place(false);
        protected.attached_stop = Some(keeper_events::AttachedStop {
            key: "stop".parse().unwrap(),
            trigger_price: "80000".parse().unwrap(),
        });
        for write in [
            Write::Place(trigger),
            Write::Place(fine),
            Write::Place(protected),
            modify,
        ] {
            assert!(action(ID, &write, None, (3, 5), None).is_err(), "{write:?}");
        }
    }

    #[test]
    fn only_what_opens_something_expires() {
        let expiry = |write| {
            let request = Request {
                id: ID,
                attached_cloid: None,
                write,
                submitted_at: 1_000,
                nonce: 1_000,
            };
            expires_after(&request, 500)
        };
        assert_eq!(expiry(Write::Place(place(false))), Some(1_500));
        assert_eq!(expiry(Write::Place(place(true))), None);
        assert_eq!(
            expiry(Write::Cancel {
                order: ID,
                key: "buy".parse().unwrap(),
                market: "BTC".into()
            }),
            None
        );
    }
}
