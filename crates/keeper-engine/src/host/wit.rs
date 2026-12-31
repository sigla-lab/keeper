//! Between the engine's types and those of `protocol/wit/strategy.wit`.
//!
//! Going in, nothing can fail. Coming out, every rule of the interface is
//! checked: what leaves here as an [`Intent`] is well formed and declared.

use keeper_events::{self as events, Decimal, Event, Intent, Timestamp, decimal};

use crate::manifest::Declared;

wasmtime::component::bindgen!({
    path: "../../protocol/wit",
    world: "strategy-component",
});

use exports::sigla::strategy::strategy as wit;
pub(super) use wit::{Control, Output, Setup};

pub(super) mod recovery {
    wasmtime::component::bindgen!({
        path: "../../protocol/wit",
        world: "sigla:recovery/recovering-strategy-component@0.1.0",
        with: {
            "sigla:strategy/strategy@0.2.0": super::exports::sigla::strategy::strategy,
        },
    });
}

// ---- In ----

pub(super) fn event(event: &Event) -> wit::Event {
    use events::EventPayload as From;
    use wit::EventPayload as To;

    let payload = match &event.payload {
        From::Start(start) => To::Start(wit::Start {
            cause: match start.cause {
                events::StartCause::Deployed => wit::StartCause::Deployed,
                events::StartCause::Resumed => wit::StartCause::Resumed,
            },
            markets: start.markets.iter().map(market_info).collect(),
            positions: start.positions.iter().map(position).collect(),
        }),
        From::Stop(cause) => To::Stop(match cause {
            events::StopCause::Paused => wit::StopCause::Paused,
            events::StopCause::Ended => wit::StopCause::Ended,
        }),
        From::CandleClosed(candle) => To::CandleClosed(wit::Candle {
            market: candle.market.clone(),
            interval: candle.interval.into(),
            open_time: candle.open_time,
            close_time: candle.close_time,
            open: decimal::text(candle.open),
            high: decimal::text(candle.high),
            low: decimal::text(candle.low),
            close: decimal::text(candle.close),
            volume: decimal::text(candle.volume),
            trades: candle.trades,
        }),
        From::Quote(quote) => To::Quote(wit::Quote {
            market: quote.market.clone(),
            mark_price: decimal::text(quote.mark_price),
            mid_price: quote.mid_price.map(decimal::text),
            oracle_price: quote.oracle_price.map(decimal::text),
        }),
        From::IntentResult(result) => To::IntentResult(wit::IntentResult {
            key: result.key.to_string(),
            outcome: match &result.outcome {
                events::IntentOutcome::Accepted => wit::IntentOutcome::Accepted,
                events::IntentOutcome::Rejected(rejection) => {
                    wit::IntentOutcome::Rejected(wit::Rejection {
                        by: match rejection.by {
                            events::RejectedBy::Engine => wit::RejectedBy::Engine,
                            events::RejectedBy::Venue => wit::RejectedBy::Venue,
                        },
                        code: rejection.code.clone(),
                        message: rejection.message.clone(),
                    })
                }
            },
        }),
        From::OrderUpdate(update) => To::OrderUpdate(wit::OrderUpdate {
            order: update.order.to_string(),
            market: update.market.clone(),
            status: match update.status {
                events::OrderStatus::Open => wit::OrderStatus::Open,
                events::OrderStatus::Triggered => wit::OrderStatus::Triggered,
                events::OrderStatus::Filled => wit::OrderStatus::Filled,
                events::OrderStatus::Canceled => wit::OrderStatus::Canceled,
                events::OrderStatus::Rejected => wit::OrderStatus::Rejected,
            },
            remaining_size: decimal::text(update.remaining_size),
            detail: update.detail.clone(),
            time: update.time,
        }),
        From::Fill(fill) => To::Fill(wit::Fill {
            order: fill.order.to_string(),
            market: fill.market.clone(),
            side: match fill.side {
                events::Side::Buy => wit::Side::Buy,
                events::Side::Sell => wit::Side::Sell,
            },
            price: decimal::text(fill.price),
            size: decimal::text(fill.size),
            fee: decimal::text(fill.fee),
            fee_token: fill.fee_token.clone(),
            closed_pnl: decimal::text(fill.closed_pnl),
            liquidity: match fill.liquidity {
                events::Liquidity::Maker => wit::Liquidity::Maker,
                events::Liquidity::Taker => wit::Liquidity::Taker,
            },
            trade_id: fill.trade_id,
            time: fill.time,
        }),
        From::Reconciled { .. } => unreachable!("recovery has its own export"),
        From::Liquidation(_) => {
            unreachable!("the engine settles liquidations without evaluating the strategy")
        }
        From::Funding(funding) => To::Funding(wit::Funding {
            market: funding.market.clone(),
            amount: decimal::text(funding.amount),
            position_size: decimal::text(funding.position_size),
            rate: decimal::text(funding.rate),
            time: funding.time,
        }),
        From::TimerFired(timer) => To::TimerFired(timer_in(timer)),
        From::TimerMissed(timer) => To::TimerMissed(timer_in(timer)),
    };
    wit::Event {
        seq: event.seq,
        time: event.time,
        payload,
    }
}

pub(super) fn market_info(info: &events::MarketInfo) -> wit::MarketInfo {
    wit::MarketInfo {
        market: info.market.clone(),
        class: match info.class {
            events::MarketClass::Perp => wit::MarketClass::Perp,
            events::MarketClass::Spot => wit::MarketClass::Spot,
        },
        size_decimals: info.size_decimals,
        max_leverage: info.max_leverage,
        mark_price: info.mark_price.map(decimal::text),
    }
}

fn position(position: &events::Position) -> wit::Position {
    wit::Position {
        market: position.market.clone(),
        size: decimal::text(position.size),
        entry_price: decimal::text(position.entry_price),
    }
}

fn timer_in(timer: &events::Timer) -> wit::Timer {
    wit::Timer {
        id: timer.id.to_string(),
        at: timer.at,
    }
}

// ---- Out ----

/// Fails with the rule that was broken. One bad intent spoils the whole output.
pub(super) fn intents(
    intents: Vec<wit::Intent>,
    declared: &Declared,
    now: Timestamp,
) -> Result<Vec<Intent>, String> {
    intents
        .into_iter()
        .enumerate()
        .map(|(index, intent)| {
            convert(intent, declared, now).map_err(|reason| format!("intent {index}: {reason}"))
        })
        .collect()
}

fn convert(intent: wit::Intent, declared: &Declared, now: Timestamp) -> Result<Intent, String> {
    use wit::Intent as From;

    let intent = match intent {
        From::PlaceOrder(order) => Intent::PlaceOrder(place_order(order, declared)?),
        From::ModifyOrder(change) => {
            let optional =
                |what, value: Option<String>| value.map(|value| positive(what, &value)).transpose();
            let change = events::ModifyOrder {
                key: name(change.key)?,
                order: name(change.order)?,
                size: optional("size", change.size)?,
                limit_price: optional("limit price", change.limit_price)?,
                trigger_price: optional("trigger price", change.trigger_price)?,
            };
            if (change.size, change.limit_price, change.trigger_price) == (None, None, None) {
                return Err("the modification changes nothing".into());
            }
            Intent::ModifyOrder(change)
        }
        From::CancelOrder(cancel) => Intent::CancelOrder(events::CancelOrder {
            key: name(cancel.key)?,
            order: name(cancel.order)?,
        }),
        From::SetLeverage(set) => {
            if set.leverage == 0 {
                return Err("the leverage is not positive".into());
            }
            Intent::SetLeverage(events::SetLeverage {
                key: name(set.key)?,
                market: market(set.market, declared)?,
                leverage: set.leverage,
            })
        }
        From::SetTimer(timer) => {
            if timer.at <= now {
                return Err(format!("the timer at {} is not in the future", timer.at));
            }
            // Past what the log can hold, and 292 million years away.
            if i64::try_from(timer.at).is_err() {
                return Err(format!("the timer at {} is out of range", timer.at));
            }
            Intent::SetTimer(events::Timer {
                id: name(timer.id)?,
                at: timer.at,
            })
        }
        From::CancelTimer(id) => Intent::CancelTimer(name(id)?),
        From::Log(entry) => Intent::Log(events::LogEntry {
            level: match entry.level {
                wit::LogLevel::Debug => events::LogLevel::Debug,
                wit::LogLevel::Info => events::LogLevel::Info,
                wit::LogLevel::Warn => events::LogLevel::Warn,
                wit::LogLevel::Error => events::LogLevel::Error,
            },
            message: entry.message,
        }),
        From::Notify(notification) => Intent::Notify(events::Notification {
            title: notification.title,
            body: notification.body,
        }),
    };
    if !declared.intents.contains(&intent.kind()) {
        return Err(format!("the manifest does not declare {:?}", intent.kind()));
    }
    Ok(intent)
}

fn place_order(order: wit::PlaceOrder, declared: &Declared) -> Result<events::PlaceOrder, String> {
    let kind = order_kind(&order.kind)?;
    let key = name(order.key)?;
    let size = if matches!(&kind, events::OrderKind::Trigger(trigger) if trigger.position_level) {
        if !order.reduce_only
            || decimal::parse(&order.size).map_err(|err| err.to_string())? != Decimal::ZERO
        {
            return Err("a position-level trigger must be reduce-only with size zero".into());
        }
        Decimal::ZERO
    } else {
        positive("size", &order.size)?
    };
    let attached_stop = if let Some(stop) = order.attached_stop {
        if order.reduce_only || !matches!(kind, events::OrderKind::Limit(_)) {
            return Err("only an opening limit order can have an attached stop".into());
        }
        let stop_key = name(stop.key)?;
        if key == stop_key {
            return Err("the attached stop needs its own key".into());
        }
        Some(events::AttachedStop {
            key: stop_key,
            trigger_price: positive("stop price", &stop.trigger_price)?,
        })
    } else {
        None
    };
    Ok(events::PlaceOrder {
        key,
        market: market(order.market, declared)?,
        side: match order.side {
            wit::Side::Buy => events::Side::Buy,
            wit::Side::Sell => events::Side::Sell,
        },
        size,
        kind,
        reduce_only: order.reduce_only,
        attached_stop,
    })
}

fn order_kind(kind: &wit::OrderKind) -> Result<events::OrderKind, String> {
    Ok(match kind {
        wit::OrderKind::Limit(limit) => events::OrderKind::Limit(events::LimitOrder {
            price: positive("price", &limit.price)?,
            time_in_force: match limit.time_in_force {
                wit::TimeInForce::Gtc => events::TimeInForce::Gtc,
                wit::TimeInForce::Ioc => events::TimeInForce::Ioc,
                wit::TimeInForce::Alo => events::TimeInForce::Alo,
            },
        }),
        wit::OrderKind::Trigger(trigger) => events::OrderKind::Trigger(events::TriggerOrder {
            trigger_price: positive("trigger price", &trigger.trigger_price)?,
            position_level: trigger.position_level,
            direction: match trigger.direction {
                wit::TriggerDirection::TakeProfit => events::TriggerDirection::TakeProfit,
                wit::TriggerDirection::StopLoss => events::TriggerDirection::StopLoss,
            },
            limit_price: trigger
                .limit_price
                .as_deref()
                .map(|price| positive("limit price", price))
                .transpose()?,
        }),
    })
}

fn positive(what: &str, text: &str) -> Result<Decimal, String> {
    let value = decimal::parse(text).map_err(|error| format!("{what}: {error}"))?;
    if value > Decimal::ZERO {
        Ok(value)
    } else {
        Err(format!("{what}: {value} is not positive"))
    }
}

fn name<T: TryFrom<String, Error = events::InvalidName>>(text: String) -> Result<T, String> {
    text.try_into()
        .map_err(|error: events::InvalidName| error.to_string())
}

fn market(market: String, declared: &Declared) -> Result<String, String> {
    if declared.markets.iter().any(|entry| entry.market == market) {
        Ok(market)
    } else {
        Err(format!(
            "the manifest does not declare the market {market:?}"
        ))
    }
}
