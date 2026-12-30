//! Equal-size grid orders. The engine persists the state and each write together.

use keeper_strategy_sdk::strategy::{
    AttachedStop, CancelOrder, Control, Event, EventPayload, Fill, Intent, IntentOutcome,
    IntentResult, LimitOrder, MarketClass, OrderKind, OrderStatus, PlaceOrder, RejectedBy,
    SetLeverage, Side, Start, StartCause, TimeInForce,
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
        if !matches!(start.cause, StartCause::Deployed) {
            return Err("Only new grids are supported".into());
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
        if mark <= Decimal::ZERO
            || match self.direction {
                Direction::Long => mark < self.lower,
                Direction::Short => mark > self.upper,
            }
        {
            return Err("The start mark is beyond the grid on the loss side".into());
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
    opening_attempt: u64,
    inventory: Option<Inventory>,
    attempt: u8,
}

#[derive(Serialize, Deserialize)]
struct Inventory {
    #[serde(with = "decimal_text")]
    limit: Decimal,
    stop_attempt: u64,
    // Even a refused proposal consumes its key. Keep the last issued key apart
    // from the opening order whose fills still belong to this cell.
    issued: u64,
    pending: bool,
    retries: u8,
    ended: bool,
    #[serde(with = "decimal_text")]
    unfilled: Decimal,
    placed_at: u64,
}

impl Cell {
    fn settle_proposal(&mut self, index: usize, result: &IntentResult) -> bool {
        let Some(inventory) = &mut self.inventory else {
            return false;
        };
        let proposal = inventory.issued;
        if !inventory.pending || result.key != format!("{index}-{}-open-{proposal}", self.round) {
            return false;
        }
        inventory.pending = false;
        if matches!(&result.outcome, IntentOutcome::Rejected(rejection)
            if matches!(rejection.by, RejectedBy::Engine) && rejection.code == "ioc-unconfirmed")
        {
            return true;
        }
        self.opening_attempt = proposal;
        if self.filled.is_zero() {
            inventory.stop_attempt = proposal;
        }
        inventory.ended = false;
        inventory.unfilled = Decimal::ZERO;
        inventory.retries += 1;
        false
    }

    fn refused_inventory(&mut self, index: usize, key: &str, code: &str) -> bool {
        if self.phase != Phase::Opening
            || key != self.key(index, "open")
            || !matches!(code, "ioc-cancel" | "iocCancelRejected" | "never-arrived")
        {
            return false;
        }
        let Some(inventory) = &mut self.inventory else {
            return false;
        };
        // A lost first request never tested liquidity. Retry at the approved
        // limit under the same bound as a lost resting order.
        if code == "never-arrived" && inventory.retries == 0 {
            return false;
        }
        inventory.ended = true;
        true
    }

    fn pause_if_exhausted(&self, index: usize, size: Decimal, effects: &mut Effects) -> bool {
        if self.phase != Phase::Opening
            || !self
                .inventory
                .as_ref()
                .is_some_and(|i| i.ended && i.retries == MAX_TOP_UPS)
        {
            return false;
        }
        let gap = decimal_to_text(size - self.filled);
        let message = format!(
            "Grid cell {index} is still short by {gap} after {MAX_TOP_UPS} inventory attempts"
        );
        effects.intents.push(notify("Grid paused", message.clone()));
        effects.control = Some(Control::Pause(message));
        true
    }

    fn key(&self, index: usize, leg: &str) -> String {
        let attempt = match leg {
            "open" => self.opening_attempt,
            "stop" => self
                .inventory
                .as_ref()
                .map_or(self.opening_attempt, |i| i.stop_attempt),
            _ => u64::from(self.attempt),
        };
        format!("{index}-{}-{leg}-{attempt}", self.round)
    }

    fn retry(&mut self, index: usize, key: &str, params: &Params, size: Decimal) -> Option<Intent> {
        match self.phase {
            Phase::Opening
                if key == self.key(index, "open")
                    && self.opening_attempt < u64::from(MAX_ATTEMPTS) =>
            {
                self.opening_attempt += 1;
                if let Some(inventory) = &mut self.inventory
                    && self.filled.is_zero()
                {
                    inventory.stop_attempt = self.opening_attempt;
                    inventory.issued = self.opening_attempt;
                }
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
            side: if params.direction == Direction::Long {
                Side::Sell
            } else {
                Side::Buy
            },
            size: decimal_to_text(size),
            kind: OrderKind::Limit(LimitOrder {
                price: decimal_to_text(if params.direction == Direction::Long {
                    self.upper
                } else {
                    self.lower
                }),
                time_in_force: TimeInForce::Gtc,
            }),
            reduce_only: true,
            attached_stop: None,
        })
    }

    fn open(&self, index: usize, params: &Params, size: Decimal) -> Intent {
        let resting_price = match params.direction {
            Direction::Long => self.lower,
            Direction::Short => self.upper,
        };
        let (price, time_in_force) = match &self.inventory {
            Some(inventory) => (inventory.limit, TimeInForce::Ioc),
            None => (resting_price, TimeInForce::Gtc),
        };
        let attempt = self
            .inventory
            .as_ref()
            .map_or(self.opening_attempt, |i| i.issued);
        Intent::PlaceOrder(PlaceOrder {
            key: format!("{index}-{}-open-{attempt}", self.round),
            market: params.market.clone(),
            side: if params.direction == Direction::Long {
                Side::Buy
            } else {
                Side::Sell
            },
            size: decimal_to_text(size - self.filled),
            kind: OrderKind::Limit(LimitOrder {
                price: decimal_to_text(price),
                time_in_force,
            }),
            reduce_only: false,
            attached_stop: self.filled.is_zero().then(|| AttachedStop {
                key: format!("{index}-{}-stop-{attempt}", self.round),
                trigger_price: decimal_to_text(params.stop_loss),
            }),
        })
    }
}

const MAX_ATTEMPTS: u8 = 3;
const MAX_TOP_UPS: u8 = 5;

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
                        phase: Phase::Opening,
                        inventory: (match params.direction {
                            Direction::Long => line[0] > mark,
                            Direction::Short => line[1] < mark,
                        })
                        .then(|| Inventory {
                            limit: params.entry_limit(mark),
                            stop_attempt: 1,
                            issued: 1,
                            pending: false,
                            retries: 0,
                            ended: false,
                            unfilled: Decimal::ZERO,
                            placed_at: event.time,
                        }),
                    })
                    .collect();
                effects.intents.push(state.request_leverage(params));
            }
            EventPayload::Stop(_) => {
                state.paused = true;
                state.leverage_attempt = 0;
            }
            EventPayload::IntentResult(result) if !state.paused => {
                if state
                    .cells
                    .iter_mut()
                    .enumerate()
                    .any(|(index, cell)| cell.settle_proposal(index, result))
                {
                    return Ok(());
                }
                if let IntentOutcome::Rejected(rejection) = &result.outcome {
                    // A stop may already have been canceled on flattening. Only
                    // the stop update permits a new entry, even after this reply.
                    if result.key.contains("-cancel-") && rejection.code == "order-not-open" {
                        return Ok(());
                    }
                    if let Some((index, cell)) =
                        state.cells.iter_mut().enumerate().find(|(index, cell)| {
                            cell.phase == Phase::Opening && cell.key(*index, "open") == result.key
                        })
                        && cell.refused_inventory(index, &result.key, &rejection.code)
                    {
                        cell.pause_if_exhausted(index, state.size, effects);
                    } else if rejection.code == "never-arrived"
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
            EventPayload::CandleClosed(candle) if !state.paused => {
                for (index, cell) in state.cells.iter_mut().enumerate() {
                    if cell.pause_if_exhausted(index, state.size, effects) {
                        break;
                    }
                    if cell.phase == Phase::Opening
                        && let Some(inventory) = &mut cell.inventory
                        && inventory.ended
                        && !inventory.pending
                        && candle.close_time > inventory.placed_at
                    {
                        inventory.limit = params.entry_limit(decimal(&candle.close)?);
                        inventory.placed_at = candle.close_time;
                        // A new key even if the previous proposal never left Keeper.
                        inventory.issued += 1;
                        inventory.pending = true;
                        effects.intents.push(cell.open(index, params, state.size));
                    }
                }
            }
            EventPayload::OrderUpdate(update) if matches!(update.status, OrderStatus::Filled) => {
                for (index, cell) in state.cells.iter_mut().enumerate() {
                    if cell.phase == Phase::Opening
                        && update.order == cell.key(index, "open")
                        && let Some(inventory) = &mut cell.inventory
                    {
                        inventory.ended = true;
                        inventory.unfilled = decimal(&update.remaining_size)?;
                        if !state.paused && inventory.unfilled + cell.filled == state.size {
                            cell.pause_if_exhausted(index, state.size, effects);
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
                    if !state.paused
                        && cell
                            .inventory
                            .as_ref()
                            .is_some_and(|i| i.unfilled + cell.filled == state.size)
                    {
                        cell.pause_if_exhausted(index, state.size, effects);
                    }
                }
            }
            EventPayload::OrderUpdate(update)
                if matches!(update.status, OrderStatus::Canceled | OrderStatus::Rejected) =>
            {
                for (index, cell) in state.cells.iter_mut().enumerate() {
                    if cell.refused_inventory(index, &update.order, &update.detail) {
                        continue;
                    }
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
                cell.inventory = None;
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
