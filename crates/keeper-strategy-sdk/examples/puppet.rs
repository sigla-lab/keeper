//! Does what the parameter `script` says and remembers what it heard, to test how
//! intents are carried out. Every line of the script is an event and what to do
//! then:
//!
//! ```text
//! start leverage l1 2
//! candle-1 place buy1 buy 0.001 87000 gtc
//! buy1-open cancel c1 buy1
//! ```
//!
//! `#` in a key stands for the number of events so far.

use keeper_strategy_sdk::strategy::{
    CancelOrder, Event, EventPayload, Intent, IntentOutcome, LimitOrder, ModifyOrder, OrderKind,
    PlaceOrder, SetLeverage, Side, StartCause, TimeInForce, Timer,
};
use keeper_strategy_sdk::{Strategy, strategy};
use serde::{Deserialize, Serialize};

struct Puppet;

#[derive(Deserialize)]
struct Params {
    market: String,
    script: String,
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    candles: u32,
    /// The names of all events, in order.
    heard: Vec<String>,
}

/// The name of an event in the script.
fn name(event: &EventPayload, candles: &mut u32) -> String {
    match event {
        EventPayload::Start(start) => match start.cause {
            StartCause::Deployed => "start".into(),
            StartCause::Resumed => "resume".into(),
        },
        EventPayload::Stop(_) => "stop".into(),
        EventPayload::CandleClosed(_) => {
            *candles += 1;
            format!("candle-{candles}")
        }
        EventPayload::Quote(_) => "quote".into(),
        EventPayload::IntentResult(result) => match &result.outcome {
            IntentOutcome::Accepted => format!("{}-accepted", result.key),
            IntentOutcome::Rejected(rejection) => {
                format!("{}-rejected:{}", result.key, rejection.code)
            }
        },
        EventPayload::OrderUpdate(update) => format!("{}-{}", update.order, update.detail),
        EventPayload::Fill(fill) => format!("{}-fill", fill.order),
        EventPayload::Funding(_) => "funding".into(),
        EventPayload::TimerFired(timer) => format!("{}-fired", timer.id),
        EventPayload::TimerMissed(timer) => format!("{}-missed", timer.id),
    }
}

fn intent(market: &str, now: u64, words: &[&str]) -> Option<Intent> {
    let optional = |word: &str| (word != "-").then(|| word.to_owned());
    Some(match *words {
        [
            "place",
            key,
            side,
            size,
            price,
            time_in_force,
            ref rest @ ..,
        ] => Intent::PlaceOrder(PlaceOrder {
            key: key.into(),
            market: market.into(),
            side: if side == "buy" { Side::Buy } else { Side::Sell },
            size: size.into(),
            kind: OrderKind::Limit(LimitOrder {
                price: price.into(),
                time_in_force: match time_in_force {
                    "gtc" => TimeInForce::Gtc,
                    "ioc" => TimeInForce::Ioc,
                    _ => TimeInForce::Alo,
                },
            }),
            reduce_only: rest == ["reduce-only"],
        }),
        ["modify", key, order, size, price] => Intent::ModifyOrder(ModifyOrder {
            key: key.into(),
            order: order.into(),
            size: optional(size),
            limit_price: optional(price),
            trigger_price: None,
        }),
        ["cancel", key, order] => Intent::CancelOrder(CancelOrder {
            key: key.into(),
            order: order.into(),
        }),
        ["leverage", key, leverage] => Intent::SetLeverage(SetLeverage {
            key: key.into(),
            market: market.into(),
            leverage: leverage.parse().ok()?,
        }),
        ["timer", id, after] => Intent::SetTimer(Timer {
            id: id.into(),
            at: now + after.parse::<u64>().ok()?,
        }),
        _ => return None,
    })
}

impl Strategy for Puppet {
    type Params = Params;
    type State = State;

    fn evaluate(
        params: &Params,
        state: &mut State,
        event: &Event,
        intents: &mut Vec<Intent>,
    ) -> Result<(), String> {
        let name = name(&event.payload, &mut state.candles);
        state.heard.push(name.clone());
        let count = state.heard.len().to_string();
        for line in params.script.lines() {
            let line = line.replace('#', &count);
            let words: Vec<_> = line.split_whitespace().collect();
            let Some((when, what)) = words.split_first() else {
                continue;
            };
            // `rejected` is any rejection.
            if *when != name && !(*when == "rejected" && name.contains("-rejected:")) {
                continue;
            }
            if what == ["fail"] {
                return Err(format!("the script says so at {name}"));
            }
            let intent = intent(&params.market, event.time, what);
            intents.push(intent.ok_or_else(|| format!("no idea how to {line}"))?);
        }
        Ok(())
    }
}

strategy!(Puppet);
