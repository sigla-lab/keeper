//! Misbehaves on request, to test the strategy host. An `order-update` says how
//! in its `detail`. Every event that ends well is counted in the state.

use keeper_strategy_sdk::strategy::{
    CancelOrder, Event, EventPayload, Intent, LimitOrder, ModifyOrder, OrderKind, PlaceOrder, Side,
    TimeInForce, Timer,
};
use keeper_strategy_sdk::{Strategy, info, strategy};

struct Faulty;

#[derive(serde::Deserialize)]
struct Params {
    market: String,
}

fn order(market: &str) -> PlaceOrder {
    PlaceOrder {
        key: "order".into(),
        market: market.into(),
        side: Side::Buy,
        size: "1".into(),
        kind: OrderKind::Limit(LimitOrder {
            price: "100.50".into(),
            time_in_force: TimeInForce::Gtc,
        }),
        reduce_only: false,
        attached_stop: None,
    }
}

fn timer(at: u64) -> Intent {
    Intent::SetTimer(Timer {
        id: "timer".into(),
        at,
    })
}

#[expect(
    unconditional_recursion,
    reason = "running out of stack is what this is for"
)]
fn recurse(depth: u64) -> u64 {
    std::hint::black_box(recurse(std::hint::black_box(depth + 1)) + 1)
}

impl Strategy for Faulty {
    type Params = Params;
    type State = u64;

    fn evaluate(
        params: &Params,
        events: &mut u64,
        event: &Event,
        effects: &mut keeper_strategy_sdk::Effects,
    ) -> Result<(), String> {
        *events += 1;
        effects.intents.push(info(format!("event {events}")));
        let EventPayload::OrderUpdate(update) = &event.payload else {
            return Ok(());
        };
        effects.intents.push(match update.detail.as_str() {
            "spin" => loop {
                std::hint::black_box(());
            },
            "hog" => {
                let mut hoard = Vec::new();
                loop {
                    // Not zeroed: fuel is charged for writing, and would run out
                    // first.
                    hoard.push(Vec::<u8>::with_capacity(1 << 20));
                    std::hint::black_box(&hoard);
                }
            }
            "flood" => info("x".repeat(5 << 20)),
            "panic" => panic!("as asked"),
            "recurse" => info(recurse(0).to_string()),
            "error" => return Err("as asked".into()),
            "good order" => Intent::PlaceOrder(order(&params.market)),
            "good timer" => timer(event.time + 1),
            "bad size" => Intent::PlaceOrder(PlaceOrder {
                size: "1e3".into(),
                ..order(&params.market)
            }),
            "zero size" => Intent::PlaceOrder(PlaceOrder {
                size: "0.0".into(),
                ..order(&params.market)
            }),
            "bad key" => Intent::PlaceOrder(PlaceOrder {
                key: "not a key".into(),
                ..order(&params.market)
            }),
            "other market" => Intent::PlaceOrder(order("OTHER")),
            "empty change" => Intent::ModifyOrder(ModifyOrder {
                key: "change".into(),
                order: "order".into(),
                size: None,
                limit_price: None,
                trigger_price: None,
            }),
            "timer now" => timer(event.time),
            "timer never" => timer(u64::MAX),
            "undeclared" => Intent::CancelOrder(CancelOrder {
                key: "cancel".into(),
                order: "order".into(),
            }),
            other => return Err(format!("no idea how to {other}")),
        });
        Ok(())
    }
}

strategy!(Faulty);
