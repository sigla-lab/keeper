//! Equal-size grid orders. The engine persists the state and each write together.

use keeper_strategy_sdk::strategy::{
    AttachedStop, CancelOrder, Control, Event, EventPayload, Fill, Intent, IntentOutcome,
    LimitOrder, MarketClass, OrderKind, OrderStatus, PlaceOrder, SetLeverage, Side, Start,
    StartCause, TimeInForce,
};
use keeper_strategy_sdk::{
    Decimal, Effects, Strategy, decimal, decimal_text, decimal_to_text, notify, strategy,
};
mod plan;
pub use plan::Estimate;
use plan::{Direction, Params};

/// Checks a complete set of deployment parameters and returns the grid preview.
pub fn estimate(params: &str) -> Result<Estimate, String> {
    serde_json::from_str::<Params>(params)
        .map_err(|error| error.to_string())?
        .plan()
}
use serde::{Deserialize, Serialize};

struct Grid;
strategy!(Grid);

impl Params {
    fn start_mark(&self, start: &Start) -> Result<Decimal, String> {
        if !matches!(start.cause, StartCause::Deployed) || self.direction != Direction::Long {
            return Err("Only new long grids are supported".into());
        }
        let market = start
            .markets
            .iter()
            .find(|m| m.market == self.market)
            .ok_or("Missing market")?;
        if !matches!(market.class, MarketClass::Perp)
            || market.size_decimals != self.market_size_decimals
            || market.max_leverage != Some(self.market_max_leverage)
        {
            return Err("Market class, size precision or leverage has changed".into());
        }
        let mark = decimal(market.mark_price.as_deref().ok_or("Missing start mark")?)?;
        if mark < self.lower || mark > self.upper {
            return Err("The start mark is outside the grid".into());
        }
        Ok(mark)
    }
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    leverage_attempt: u8,
    paused: bool,
    cells: Vec<Cell>,
    completed_rounds: u64,
    #[serde(with = "decimal_text")]
    grid_profit: Decimal,
    #[serde(with = "decimal_text")]
    size: Decimal,
}

#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Idle,
    Opening,
    Closing,
    CancelingStop,
}

#[derive(Serialize, Deserialize)]
struct Cell {
    #[serde(with = "decimal_text")]
    lower: Decimal,
    #[serde(with = "decimal_text")]
    upper: Decimal,
    round: u64,
    #[serde(with = "decimal_text")]
    filled: Decimal,
    #[serde(with = "decimal_text")]
    net: Decimal,
    phase: Phase,
    stop_canceled: bool,
    opening_attempt: u8,
    attempt: u8,
}

impl Cell {
    fn key(&self, index: usize, leg: &str) -> String {
        let attempt = if matches!(leg, "open" | "stop") {
            self.opening_attempt
        } else {
            self.attempt
        };
        format!("{index}-{}-{leg}-{attempt}", self.round)
    }

    fn retry(&mut self, index: usize, key: &str, params: &Params, size: Decimal) -> Option<Intent> {
        match self.phase {
            Phase::Opening
                if key == self.key(index, "open") && self.opening_attempt < MAX_ATTEMPTS =>
            {
                self.opening_attempt += 1;
                Some(self.open(index, params, size))
            }
            Phase::Closing if key == self.key(index, "close") && self.attempt < MAX_ATTEMPTS => {
                self.attempt += 1;
                Some(self.close(index, params, size))
            }
            Phase::CancelingStop
                if key == self.key(index, "cancel") && self.attempt < MAX_ATTEMPTS =>
            {
                self.attempt += 1;
                Some(self.cancel(index))
            }
            _ => None,
        }
    }

    fn cancel(&self, index: usize) -> Intent {
        Intent::CancelOrder(CancelOrder {
            key: self.key(index, "cancel"),
            order: self.key(index, "stop"),
        })
    }

    fn canceled(&mut self, index: usize, order: &str, detail: &str) -> bool {
        if order == self.key(index, "stop") {
            self.stop_canceled = true;
            // Flattening can cancel the stop before the last exit fill arrives.
            return !matches!(self.phase, Phase::Idle | Phase::CancelingStop)
                && detail != "reduceOnlyCanceled";
        }
        if order == self.key(index, "open") && self.phase == Phase::Opening {
            self.phase = Phase::Idle;
            return true;
        }
        self.phase == Phase::Closing && order == self.key(index, "close")
    }

    fn fill(
        &mut self,
        index: usize,
        params: &Params,
        size: Decimal,
        fill: &Fill,
        intents: &mut Vec<Intent>,
    ) -> Result<Option<Decimal>, String> {
        let leg = match self.phase {
            Phase::Opening => "open",
            Phase::Closing => "close",
            _ => return Ok(None),
        };
        if fill.order != self.key(index, leg) {
            return Ok(None);
        }
        let quantity = decimal(&fill.size)?;
        let value = decimal(&fill.price)? * quantity;
        self.net += match fill.side {
            Side::Buy => -value,
            Side::Sell => value,
        } - decimal(&fill.fee)?;
        self.filled += quantity;
        if self.filled != size {
            return Ok(None);
        }
        self.filled = Decimal::ZERO;
        if self.phase == Phase::Opening {
            self.phase = Phase::Closing;
            intents.push(self.close(index, params, size));
            return Ok(None);
        }
        self.phase = Phase::CancelingStop;
        self.attempt = 1;
        if !self.stop_canceled {
            intents.push(self.cancel(index));
        }
        Ok(Some(std::mem::take(&mut self.net)))
    }

    fn close(&self, index: usize, params: &Params, size: Decimal) -> Intent {
        Intent::PlaceOrder(PlaceOrder {
            key: self.key(index, "close"),
            market: params.market.clone(),
            side: Side::Sell,
            size: decimal_to_text(size),
            kind: OrderKind::Limit(LimitOrder {
                price: decimal_to_text(self.upper),
                time_in_force: TimeInForce::Gtc,
            }),
            reduce_only: true,
            attached_stop: None,
        })
    }

    fn open(&self, index: usize, params: &Params, size: Decimal) -> Intent {
        Intent::PlaceOrder(PlaceOrder {
            key: self.key(index, "open"),
            market: params.market.clone(),
            side: Side::Buy,
            size: decimal_to_text(size),
            kind: OrderKind::Limit(LimitOrder {
                price: decimal_to_text(self.lower),
                time_in_force: TimeInForce::Gtc,
            }),
            reduce_only: false,
            attached_stop: Some(AttachedStop {
                key: self.key(index, "stop"),
                trigger_price: decimal_to_text(params.stop_loss),
            }),
        })
    }
}

const MAX_ATTEMPTS: u8 = 3;

impl State {
    fn request_leverage(&mut self, params: &Params) -> Intent {
        self.leverage_attempt += 1;
        Intent::SetLeverage(SetLeverage {
            key: format!("leverage-{}", self.leverage_attempt),
            market: params.market.clone(),
            leverage: params.leverage,
        })
    }

    fn retry(&mut self, params: &Params, key: &str) -> Option<Intent> {
        if self.leverage_attempt > 0
            && key == format!("leverage-{}", self.leverage_attempt)
            && self.leverage_attempt < MAX_ATTEMPTS
        {
            return Some(self.request_leverage(params));
        }
        let index = key.split_once('-')?.0.parse::<usize>().ok()?;
        self.cells
            .get_mut(index)?
            .retry(index, key, params, self.size)
    }
}

impl Strategy for Grid {
    type Params = Params;
    type State = State;

    fn check(params: &Params) -> Result<(), String> {
        params.plan().map(drop)
    }

    fn evaluate(
        params: &Params,
        state: &mut State,
        event: &Event,
        effects: &mut Effects,
    ) -> Result<(), String> {
        match &event.payload {
            EventPayload::Start(start) => {
                let mark = match params.start_mark(start) {
                    Ok(mark) => mark,
                    Err(reason) => {
                        effects.intents.push(notify("Grid could not start", reason));
                        effects.control = Some(Control::End(false));
                        return Ok(());
                    }
                };
                let plan = params.plan()?;
                state.size = plan.size;
                state.cells = plan
                    .lines
                    .windows(2)
                    .map(|line| Cell {
                        lower: line[0],
                        upper: line[1],
                        round: 1,
                        filled: Decimal::ZERO,
                        net: Decimal::ZERO,
                        stop_canceled: false,
                        opening_attempt: 1,
                        attempt: 1,
                        phase: if line[0] <= mark {
                            Phase::Opening
                        } else {
                            Phase::Idle
                        },
                    })
                    .collect();
                effects.intents.push(state.request_leverage(params));
            }
            EventPayload::Stop(_) => {
                state.paused = true;
                state.leverage_attempt = 0;
            }
            EventPayload::IntentResult(result) if !state.paused => {
                if let IntentOutcome::Rejected(rejection) = &result.outcome {
                    // A stop may already have been canceled on flattening. Only
                    // the stop update permits a new entry, even after this reply.
                    if result.key.contains("-cancel-") && rejection.code == "order-not-open" {
                        return Ok(());
                    }
                    if rejection.code == "never-arrived"
                        && let Some(retry) = state.retry(params, &result.key)
                    {
                        effects.intents.push(retry);
                    } else {
                        effects.control = Some(Control::Pause(format!(
                            "{}: {}",
                            result.key, rejection.code
                        )));
                    }
                } else if state.leverage_attempt > 0
                    && result.key == format!("leverage-{}", state.leverage_attempt)
                {
                    state.leverage_attempt = 0;
                    for (index, cell) in state.cells.iter().enumerate() {
                        if cell.phase == Phase::Opening {
                            effects.intents.push(cell.open(index, params, state.size));
                        }
                    }
                }
            }
            EventPayload::Fill(fill) => {
                for (index, cell) in state.cells.iter_mut().enumerate() {
                    if let Some(profit) =
                        cell.fill(index, params, state.size, fill, &mut effects.intents)?
                    {
                        state.grid_profit += profit;
                        state.completed_rounds += 1;
                    }
                }
            }
            EventPayload::OrderUpdate(update)
                if matches!(update.status, OrderStatus::Canceled | OrderStatus::Rejected) =>
            {
                for (index, cell) in state.cells.iter_mut().enumerate() {
                    if cell.canceled(index, &update.order, &update.detail) && !state.paused {
                        effects.control = Some(Control::Pause(format!(
                            "Order {} ended early",
                            update.order
                        )));
                    }
                }
            }
            _ => return Ok(()),
        }
        for (index, cell) in state.cells.iter_mut().enumerate() {
            if cell.phase == Phase::CancelingStop && cell.stop_canceled {
                cell.round += 1;
                cell.stop_canceled = false;
                cell.opening_attempt = 1;
                cell.attempt = 1;
                if state.paused {
                    cell.phase = Phase::Idle;
                } else {
                    cell.phase = Phase::Opening;
                    effects.intents.push(cell.open(index, params, state.size));
                }
            }
        }
        effects.view = Some(
            serde_json::json!({
                "grid_profit": decimal_to_text(state.grid_profit),
                "completed_rounds": state.completed_rounds,
                "cells": state.cells.iter().map(|cell| serde_json::json!({
                    "state": cell.phase, "round": cell.round,
                })).collect::<Vec<_>>(),
            })
            .to_string(),
        );
        Ok(())
    }
}
