//! Built-in dollar-cost averaging strategy: buys a fixed amount at a fixed
//! interval until the total is spent.
//!
//! - The first purchase is due at the start, the others at whole intervals after
//!   it. A timer marks each of them.
//! - A purchase needs a recent price. Without one it waits a few minutes for the
//!   next candle and is then skipped, like one whose timer was missed. Nothing is
//!   ever made up for.
//! - An order is for at most `amount_per_purchase`, even if it fills at the worst
//!   price it allows. So the total is a hard limit (fees come on top).
//! - What an order did not fill goes back into the total and is spent by a later
//!   purchase.
//! - On a perpetual market, nothing is bought before a leverage of 1 is
//!   confirmed.

use std::collections::BTreeMap;

use keeper_strategy_sdk::strategy::{
    Event, EventPayload, Intent, IntentOutcome, IntentResult, LimitOrder, MarketClass, OrderKind,
    OrderStatus, OrderUpdate, PlaceOrder, SetLeverage, Side, Start, StartCause, StopCause,
    TimeInForce, Timer,
};
use keeper_strategy_sdk::{
    Decimal, Strategy, decimal, decimal_text, decimal_to_text, floor_price, floor_size, info,
    notify, strategy, warn,
};
use serde::{Deserialize, Serialize};

const TIMER: &str = "purchase";
const LEVERAGE: u32 = 1;
const MINUTE_MS: u64 = 60_000;
/// How long a purchase waits for a price.
const LONGEST_WAIT_MS: u64 = 5 * MINUTE_MS;
/// The oldest candle to take a price from. They close every minute.
const OLDEST_PRICE_MS: u64 = 2 * MINUTE_MS;

struct Dca;

strategy!(Dca);

#[derive(Deserialize)]
struct Params {
    market: String,
    #[serde(with = "decimal_text")]
    amount_per_purchase: Decimal,
    #[serde(with = "decimal_text")]
    total_amount: Decimal,
    /// In seconds.
    interval: u64,
    /// In percent.
    #[serde(with = "decimal_text")]
    max_slippage: Decimal,
}

impl Params {
    fn interval_ms(&self) -> u64 {
        self.interval.saturating_mul(1000)
    }
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    grid: Option<Grid>,
    leverage: Leverage,
    last_close: Option<Close>,
    /// When the purchase that waits for a price or for the leverage was planned.
    due: Option<u64>,
    /// How much of the total is used up by finished orders.
    #[serde(with = "decimal_text")]
    spent: Decimal,
    /// Orders that are not finished, by key, with their size. Each of them holds
    /// back the amount of one purchase.
    open: BTreeMap<String, OpenOrder>,
    finished: bool,
}

/// What prices and sizes have to fit.
#[derive(Serialize, Deserialize)]
struct Grid {
    spot: bool,
    size_decimals: u32,
}

#[derive(Default, PartialEq, Eq, Serialize, Deserialize)]
enum Leverage {
    #[default]
    Unknown,
    /// Asked for under this key.
    Requested(String),
    /// Confirmed, or there is none.
    Settled,
}

#[derive(Serialize, Deserialize)]
struct Close {
    #[serde(with = "decimal_text")]
    price: Decimal,
    time: u64,
}

#[derive(Serialize, Deserialize)]
struct OpenOrder {
    #[serde(with = "decimal_text")]
    size: Decimal,
}

impl Strategy for Dca {
    type Params = Params;
    type State = State;

    fn check(params: &Params) -> Result<(), String> {
        if params.total_amount < params.amount_per_purchase {
            return Err("the total amount is less than one purchase".into());
        }
        Ok(())
    }

    fn evaluate(
        params: &Params,
        state: &mut State,
        event: &Event,
        effects: &mut keeper_strategy_sdk::Effects,
    ) -> Result<(), String> {
        let mut run = Run {
            params,
            state,
            seq: event.seq,
            now: event.time,
            intents: &mut effects.intents,
        };
        match &event.payload {
            EventPayload::Start(start) => run.start(start),
            EventPayload::Stop(cause) => {
                run.state.due = None;
                run.state.finished |= matches!(cause, StopCause::Ended);
                Ok(())
            }
            EventPayload::CandleClosed(candle) => {
                run.state.last_close = Some(Close {
                    price: decimal(&candle.close)?,
                    time: candle.close_time,
                });
                run.buy_if_due()
            }
            EventPayload::IntentResult(result) => run.intent_result(result),
            EventPayload::OrderUpdate(update) => run.order_update(update),
            EventPayload::TimerFired(timer) => run.purchase_due(timer),
            EventPayload::TimerMissed(timer) => {
                run.purchase_missed(timer);
                Ok(())
            }
            EventPayload::Fill(fill) => {
                run.log(format!(
                    "bought {} {} at {}, fee {} {}",
                    fill.size, fill.market, fill.price, fill.fee, fill.fee_token
                ));
                Ok(())
            }
            EventPayload::Quote(_) | EventPayload::Funding(_) => Ok(()),
        }
    }
}

/// One evaluation.
struct Run<'a> {
    params: &'a Params,
    state: &'a mut State,
    seq: u64,
    now: u64,
    intents: &'a mut Vec<Intent>,
}

impl Run<'_> {
    fn log(&mut self, message: String) {
        self.intents.push(info(message));
    }

    /// Something the user has to know about.
    fn alert(&mut self, title: &str, message: String) {
        self.intents.push(warn(format!("{title}: {message}")));
        self.intents.push(notify(title, message));
    }

    fn start(&mut self, start: &Start) -> Result<(), String> {
        let market = start
            .markets
            .iter()
            .find(|info| info.market == self.params.market)
            .ok_or("the market is not part of the deployment")?;
        self.state.grid = Some(Grid {
            spot: matches!(market.class, MarketClass::Spot),
            size_decimals: market.size_decimals,
        });
        if market.max_leverage.is_some() {
            // Also after a pause: the user may have changed it.
            self.request_leverage();
        } else {
            self.state.leverage = Leverage::Settled;
        }
        // After a pause, the timer from before it is still there or is reported
        // as missed.
        if let StartCause::Deployed = start.cause {
            self.state.due = Some(self.now);
            self.set_timer(self.now);
        }
        Ok(())
    }

    fn request_leverage(&mut self) {
        // Not the time: two starts can have the same one if the clock of the
        // machine was set back.
        let key = format!("leverage-{}", self.seq);
        self.intents.push(Intent::SetLeverage(SetLeverage {
            key: key.clone(),
            market: self.params.market.clone(),
            leverage: LEVERAGE,
        }));
        self.state.leverage = Leverage::Requested(key);
    }

    /// Sets the timer for the first purchase after now, counting in whole
    /// intervals from another one.
    fn set_timer(&mut self, planned: u64) {
        let interval = self.params.interval_ms();
        let passed = self.now.saturating_sub(planned) / interval;
        self.intents.push(Intent::SetTimer(Timer {
            id: TIMER.into(),
            at: planned.saturating_add((passed + 1).saturating_mul(interval)),
        }));
    }

    fn purchase_due(&mut self, timer: &Timer) -> Result<(), String> {
        if self.state.finished {
            return Ok(());
        }
        self.skip_due("no price in time");
        self.set_timer(timer.at);
        if !self.affordable() {
            // Finished orders end the strategy right away. So there is one whose
            // fate is not known, and it may leave something to spend.
            self.log("waiting for the last orders".into());
            return Ok(());
        }
        self.state.due = Some(timer.at);
        if self.state.leverage == Leverage::Unknown {
            self.request_leverage();
        }
        self.buy_if_due()
    }

    fn purchase_missed(&mut self, timer: &Timer) {
        if self.state.finished {
            return;
        }
        self.skip_due("no price in time");
        self.state.due = Some(timer.at);
        self.skip_due("Keeper was not running");
        self.set_timer(timer.at);
    }

    fn skip_due(&mut self, reason: &str) {
        if let Some(planned) = self.state.due.take() {
            self.intents.push(warn(format!(
                "skipped the purchase planned for {planned}: {reason}"
            )));
        }
    }

    fn buy_if_due(&mut self) -> Result<(), String> {
        let Some(planned) = self.state.due else {
            return Ok(());
        };
        if self.now.saturating_sub(planned) > LONGEST_WAIT_MS {
            self.skip_due("no price in time");
            return Ok(());
        }
        let price = match &self.state.last_close {
            Some(close) if self.now.saturating_sub(close.time) <= OLDEST_PRICE_MS => close.price,
            _ => return Ok(()),
        };
        if self.state.leverage != Leverage::Settled {
            return Ok(());
        }
        let grid = self.state.grid.as_ref().ok_or("there was no start")?;

        let class = if grid.spot {
            MarketClass::Spot
        } else {
            MarketClass::Perp
        };
        let worst = price * (Decimal::ONE + self.params.max_slippage / Decimal::ONE_HUNDRED);
        let limit = floor_price(worst, class, grid.size_decimals);
        let size = if limit.is_zero() {
            Decimal::ZERO
        } else {
            floor_size(self.params.amount_per_purchase / limit, grid.size_decimals)
        };
        if size.is_zero() {
            // Not an error: that would discard the timer for the next purchase
            // along with this one.
            self.state.due = None;
            self.alert(
                "DCA purchase skipped",
                format!(
                    "{} USDC does not make a valid order for {} at {price}",
                    self.params.amount_per_purchase, self.params.market
                ),
            );
            return Ok(());
        }

        let key = format!("buy-{planned}");
        self.intents.push(Intent::PlaceOrder(PlaceOrder {
            key: key.clone(),
            market: self.params.market.clone(),
            side: Side::Buy,
            size: decimal_to_text(size),
            kind: OrderKind::Limit(LimitOrder {
                price: decimal_to_text(limit),
                time_in_force: TimeInForce::Ioc,
            }),
            reduce_only: false,
            attached_stop: None,
        }));
        self.state.open.insert(key, OpenOrder { size });
        self.state.due = None;
        Ok(())
    }

    /// Whether the total has room for one more purchase, if every open order
    /// fills.
    fn affordable(&self) -> bool {
        let held_back = Decimal::from(self.state.open.len()) * self.params.amount_per_purchase;
        self.state.spent + held_back + self.params.amount_per_purchase <= self.params.total_amount
    }

    fn intent_result(&mut self, result: &IntentResult) -> Result<(), String> {
        let rejection = match &result.outcome {
            IntentOutcome::Accepted => None,
            IntentOutcome::Rejected(rejection) => Some(rejection.message.clone()),
        };
        if self.state.leverage == Leverage::Requested(result.key.clone()) {
            match rejection {
                None => {
                    self.state.leverage = Leverage::Settled;
                    return self.buy_if_due();
                }
                Some(message) => {
                    // Asked for again at the next purchase.
                    self.state.leverage = Leverage::Unknown;
                    self.skip_due("the leverage could not be set");
                    self.alert("DCA could not set the leverage", message);
                }
            }
        } else if let Some(message) = rejection
            && self.state.open.remove(&result.key).is_some()
        {
            self.alert("DCA purchase rejected", message);
        }
        Ok(())
    }

    fn order_update(&mut self, update: &OrderUpdate) -> Result<(), String> {
        if matches!(update.status, OrderStatus::Open | OrderStatus::Triggered) {
            return Ok(());
        }
        let Some(OpenOrder { size }) = self.state.open.remove(&update.order) else {
            return Ok(());
        };
        let remaining = decimal(&update.remaining_size)?;
        let amount = self.params.amount_per_purchase;
        if remaining.is_zero() {
            self.state.spent += amount;
        } else {
            self.state.spent += amount * (size - remaining) / size;
            self.alert(
                "DCA purchase not filled in full",
                format!(
                    "{} of {} {} left ({})",
                    update.remaining_size,
                    decimal_to_text(size),
                    update.market,
                    update.detail
                ),
            );
        }
        if self.state.open.is_empty() && !self.affordable() {
            self.state.finished = true;
            self.state.due = None;
            let spent = decimal_to_text(self.state.spent.round_dp(2));
            let message = format!("Spent {spent} of {} USDC", self.params.total_amount);
            self.log(message.clone());
            self.intents.push(notify("DCA finished", message));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
