//! Equal-size grid orders. The engine persists the state and each write together.

use keeper_strategy_sdk::strategy::{
    AttachedStop, CancelOrder, Control, Event, EventPayload, Fill, Intent, IntentOutcome,
    LimitOrder, MarketClass, MarketInfo, OrderKind, OrderStatus, PlaceOrder, SetLeverage, Side,
    StartCause, TimeInForce, TriggerDirection, TriggerOrder,
};
use keeper_strategy_sdk::{
    Decimal, Effects, Strategy, decimal, decimal_text, decimal_to_text, notify,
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
mod component {
    use super::{Effects, Grid, Params, State};
    use keeper_strategy_sdk::{evaluate, export, read_params, recovery, strategy};
    use std::sync::OnceLock;

    struct Component;
    static PARAMS: OnceLock<Params> = OnceLock::new();

    impl strategy::Guest for Component {
        fn init(setup: strategy::Setup) -> Result<(), String> {
            PARAMS
                .set(read_params::<Grid>(&setup)?)
                .map_err(|_| "init was called twice".into())
        }

        fn evaluate(state: Vec<u8>, event: strategy::Event) -> Result<strategy::Output, String> {
            evaluate::<Grid>(PARAMS.get().ok_or("init was not called")?, &state, &event)
        }
    }

    impl recovery::Guest for Component {
        fn reconcile(
            state: Vec<u8>,
            time: u64,
            markets: Vec<strategy::MarketInfo>,
            armed: Vec<String>,
        ) -> Result<strategy::Output, String> {
            let params = PARAMS.get().ok_or("init was not called")?;
            let mut state: State =
                serde_json::from_slice(&state).map_err(|error| error.to_string())?;
            let mut effects = Effects::default();
            state.reconcile(params, time, &markets, &armed, &mut effects);
            state.note_pause(&effects);
            effects.view = Some(state.view());
            Ok(strategy::Output {
                state: serde_json::to_vec(&state).map_err(|error| error.to_string())?,
                intents: effects.intents,
                control: effects.control,
                view: effects.view,
            })
        }
    }

    export!(Component);
}

impl Params {
    fn stop(&self, key: String, size: Decimal) -> Intent {
        Intent::PlaceOrder(PlaceOrder {
            key,
            market: self.market.clone(),
            side: match self.direction {
                Direction::Long => Side::Sell,
                Direction::Short => Side::Buy,
            },
            size: decimal_to_text(size),
            kind: OrderKind::Trigger(TriggerOrder {
                direction: TriggerDirection::StopLoss,
                trigger_price: decimal_to_text(self.stop_loss),
                limit_price: None,
                position_level: size.is_zero(),
            }),
            reduce_only: true,
            attached_stop: None,
        })
    }

    fn mark(&self, markets: &[MarketInfo]) -> Result<Decimal, String> {
        let market = markets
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
        if mark <= Decimal::ZERO {
            return Err("The start mark is not a price".into());
        }
        Ok(mark)
    }

    /// Whether every cell would open at once, right next to the stop.
    fn is_on_loss_side(&self, price: Decimal) -> bool {
        match self.direction {
            Direction::Long => price < self.lower,
            Direction::Short => price > self.upper,
        }
    }

    /// The mark for a start or a resume, which assign all cells.
    fn start_mark(&self, markets: &[MarketInfo]) -> Result<Decimal, String> {
        let mark = self.mark(markets)?;
        if self.is_on_loss_side(mark) {
            return Err("The start mark is beyond the grid on the loss side".into());
        }
        Ok(mark)
    }
}

#[derive(Default, Serialize, Deserialize)]
struct State {
    leverage_attempt: u64,
    leverage_pending: bool,
    leverage_retries: u8,
    paused: bool,
    outside: bool,
    mark_time: u64,
    flattened: bool,
    #[serde(with = "decimal_text")]
    position: Decimal,
    backstop: Option<String>,
    backstop_attempt: u64,
    backstop_retries: u8,
    backstop_replaced: bool,
    backstop_disabled: bool,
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
    #[serde(default)]
    exit_missing: bool,
    stop_replaced: bool,
    replacement_key: Option<String>,
    /// How often the replacement was sent again because it never arrived.
    #[serde(default)]
    replacement_retries: u8,
    /// How many replacements this round has had. Each needs its own key.
    #[serde(default)]
    replacements: u64,
    rebuilding: bool,
    repartitioning: bool,
    withdraw_attempt: u8,
    opening_attempt: u64,
    inventory: Option<Inventory>,
    attempt: u8,
}

#[derive(Serialize, Deserialize)]
struct Inventory {
    #[serde(with = "decimal_text")]
    limit: Decimal,
    stop_attempt: u64,
    retries: u8,
    ended: bool,
    placed_at: u64,
}

impl Cell {
    fn needs_inventory(&self, params: &Params, mark: Decimal) -> bool {
        match params.direction {
            Direction::Long => self.lower > mark,
            Direction::Short => self.upper < mark,
        }
    }

    fn reopen(&mut self, params: &Params, mark: Decimal, time: u64) {
        self.phase = Phase::Opening;
        self.opening_attempt += 1;
        self.withdraw_attempt = 0;
        // A canceled resting parent takes its child with it. Keep the position
        // stop, buy only the gap and install a full cell stop on completion.
        // A partial IOC already has its full stop, so retain that key.
        let partial = !self.filled.is_zero();
        // Repricing a pending top-up replaces the same attempt. A confirmed
        // shortfall waits for a new candle or an explicit resume.
        let retries = self
            .inventory
            .as_ref()
            .filter(|i| partial && !i.ended)
            .map_or(0, |i| i.retries);
        let stop_attempt = if partial {
            self.rebuilding |= self.inventory.is_none() || self.stop_canceled;
            self.inventory
                .as_ref()
                .map_or(self.opening_attempt, |i| i.stop_attempt)
        } else {
            self.rebuilding = false;
            self.replacement_key = None;
            self.replacement_retries = 0;
            self.opening_attempt
        };
        self.stop_canceled = false;
        self.inventory = (partial || self.needs_inventory(params, mark)).then(|| Inventory {
            limit: params.entry_limit(mark),
            stop_attempt,
            retries,
            ended: false,
            placed_at: time,
        });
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

    fn pause_if_exhausted(&self, index: usize, size: Decimal, effects: &mut Effects) {
        if !self
            .inventory
            .as_ref()
            .is_some_and(|i| i.retries == MAX_TOP_UPS)
        {
            return;
        }
        let gap = decimal_to_text(size - self.filled);
        let message = format!(
            "Grid cell {index} is still short by {gap} after {MAX_TOP_UPS} inventory attempts"
        );
        effects.intents.push(notify("Grid paused", message.clone()));
        effects.control = Some(Control::Pause(message));
    }

    fn key(&self, index: usize, leg: &str) -> String {
        if leg == "stop"
            && let Some(key) = &self.replacement_key
        {
            return key.clone();
        }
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
                if self.repartitioning
                    && self.withdraw_attempt < MAX_ATTEMPTS
                    && key
                        == format!(
                            "{index}-{}-withdraw-{}-{}",
                            self.round, self.opening_attempt, self.withdraw_attempt
                        ) =>
            {
                Some(self.withdraw(index))
            }
            Phase::Opening
                if key == self.key(index, "open")
                    && self.opening_attempt < u64::from(MAX_ATTEMPTS) =>
            {
                self.opening_attempt += 1;
                if let Some(inventory) = &mut self.inventory
                    && self.filled.is_zero()
                {
                    inventory.stop_attempt = self.opening_attempt;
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

    fn withdraw(&mut self, index: usize) -> Intent {
        self.withdraw_attempt += 1;
        Intent::CancelOrder(CancelOrder {
            key: format!(
                "{index}-{}-withdraw-{}-{}",
                self.round, self.opening_attempt, self.withdraw_attempt
            ),
            order: self.key(index, "open"),
        })
    }

    fn cancel(&self, index: usize) -> Intent {
        Intent::CancelOrder(CancelOrder {
            key: self.key(index, "cancel"),
            order: self.key(index, "stop"),
        })
    }

    /// Hyperliquid cancels a resting entry that has no margin left without its
    /// stop. Nothing would remove that stop from an account without a position.
    fn release_stop(&self, index: usize, order: &str, detail: &str) -> Option<Intent> {
        let is_orphan = detail == "marginCanceled"
            && self.phase == Phase::Opening
            && self.inventory.is_none()
            && !self.rebuilding
            && order == self.key(index, "open");
        is_orphan.then(|| {
            Intent::CancelOrder(CancelOrder {
                key: format!("{index}-{}-release-{}", self.round, self.opening_attempt),
                order: self.key(index, "stop"),
            })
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
        if self.phase == Phase::Closing && order == self.key(index, "close") {
            self.exit_missing = true;
            return true;
        }
        false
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
            Phase::Opening | Phase::Idle => "open",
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
        if self.phase == Phase::Opening || self.phase == Phase::Idle {
            self.phase = Phase::Closing;
            self.repartitioning = false;
            if self.rebuilding {
                self.rebuilding = false;
                self.replace_stop(index, params, size, intents);
            }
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

    fn replace_stop(
        &mut self,
        index: usize,
        params: &Params,
        size: Decimal,
        intents: &mut Vec<Intent>,
    ) {
        let mut key = format!("{index}-{}-stop-replacement", self.round);
        if self.replacements > 0 {
            key = format!("{key}-{}", self.replacements);
        }
        self.replacements += 1;
        self.replacement_key = Some(key.clone());
        self.stop_canceled = false;
        intents.push(params.stop(key, size));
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
        Intent::PlaceOrder(PlaceOrder {
            key: self.key(index, "open"),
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
                key: self.key(index, "stop"),
                trigger_price: decimal_to_text(params.stop_loss),
            }),
        })
    }
}

const MAX_ATTEMPTS: u8 = 3;
const MAX_TOP_UPS: u8 = 5;

impl State {
    fn resume_obstacle(&self) -> Option<String> {
        if self.backstop_disabled && !self.position.is_zero() {
            return Some(
                "The position stop is missing. End the grid or close the position.".into(),
            );
        }
        for (index, cell) in self.cells.iter().enumerate() {
            if cell.exit_missing {
                return Some(format!(
                    "Grid cell {index} lost its exit. End the grid or close the position."
                ));
            }
            if cell.stop_canceled
                && cell.stop_replaced
                // The stop of a resting entry goes with its parent. The rest of
                // that entry brings a new one.
                && (cell.phase == Phase::Closing
                    || cell.inventory.is_some() && !cell.filled.is_zero())
            {
                return Some(format!(
                    "Grid cell {index} lost its replacement stop. End the grid or close the position."
                ));
            }
        }
        None
    }

    /// Says once that the price has left the range. The stop speaks for itself.
    fn note_range(&mut self, params: &Params, price: Decimal, effects: &mut Effects) {
        let outside = price < params.lower || price > params.upper;
        let before_stop = match params.direction {
            Direction::Long => price > params.stop_loss,
            Direction::Short => price < params.stop_loss,
        };
        if outside && !self.outside && before_stop {
            effects.intents.push(notify(
                "Grid outside its range",
                "The grid keeps its orders and position. Trading continues when the price returns.",
            ));
        }
        self.outside = outside;
    }

    /// Nobody tells the grid about a pause that it asks for itself.
    fn note_pause(&mut self, effects: &Effects) {
        self.paused |= matches!(effects.control, Some(Control::Pause(_)));
    }

    fn reconcile(
        &mut self,
        params: &Params,
        time: u64,
        markets: &[MarketInfo],
        armed: &[String],
        effects: &mut Effects,
    ) {
        self.check_protection(params, armed, effects);
        if self.paused || effects.control.is_some() {
            return;
        }
        // Without its leverage the grid has not begun, or not begun again.
        let mark = if self.leverage_pending {
            params.start_mark(markets)
        } else {
            params.mark(markets)
        };
        let mark = match mark {
            Ok(mark) => mark,
            Err(reason) => {
                effects.intents.push(notify("Grid ending", reason));
                effects.control = Some(Control::End(false));
                return;
            }
        };
        self.mark_time = time;
        self.note_range(params, mark, effects);
        if params.is_on_loss_side(mark) {
            // What rests was approved at its price and stays. A top-up at the market
            // would buy next to the stop, so its cell waits for the price to return.
            for (index, cell) in self.cells.iter_mut().enumerate() {
                if cell.phase == Phase::Opening
                    && !cell.repartitioning
                    && cell.inventory.as_ref().is_some_and(|i| !i.ended)
                {
                    cell.repartitioning = true;
                    effects.intents.push(cell.withdraw(index));
                }
            }
            return;
        }
        // If a resting entry must become an IOC, first retire it and its
        // child. The host will compare again before a replacement is priced.
        for (index, cell) in self.cells.iter_mut().enumerate() {
            if cell.phase != Phase::Opening || cell.repartitioning {
                continue;
            }
            // A partially filled resting parent keeps its place in the book.
            // A pending IOC for a gap still needs the fresh limit.
            let partial = !cell.filled.is_zero();
            if partial && cell.inventory.is_none() {
                continue;
            }
            let immediate = partial || cell.needs_inventory(params, mark);
            if self.leverage_pending {
                cell.opening_attempt -= 1;
                cell.reopen(params, mark, time);
            } else if cell.inventory.as_ref().is_some_and(|i| i.ended) {
                if !immediate {
                    cell.phase = Phase::Idle;
                }
            } else if cell.inventory.is_some() != immediate
                || cell
                    .inventory
                    .as_ref()
                    .is_some_and(|i| i.limit != params.entry_limit(mark))
            {
                cell.repartitioning = true;
                effects.intents.push(cell.withdraw(index));
            }
        }
        if self.cells.iter().any(|cell| cell.repartitioning) {
            return;
        }
        for (index, cell) in self.cells.iter_mut().enumerate() {
            if cell.phase == Phase::Idle {
                cell.reopen(params, mark, time);
                effects.intents.push(cell.open(index, params, self.size));
            }
        }
    }

    fn check_protection(&mut self, params: &Params, armed: &[String], effects: &mut Effects) {
        if self.position.is_zero()
            || self
                .backstop
                .as_ref()
                .is_some_and(|key| armed.contains(key))
        {
            return;
        }
        let unprotected: Decimal = self
            .cells
            .iter()
            .enumerate()
            .filter(|(index, cell)| {
                matches!(cell.phase, Phase::Opening | Phase::Idle)
                    && cell.inventory.is_none()
                    && cell.filled < self.size
                    && !armed.contains(&cell.key(*index, "stop"))
            })
            .map(|(_, cell)| cell.filled)
            .sum();
        if self.flattened && !unprotected.is_zero() && unprotected == self.position.abs() {
            effects.intents.push(notify(
                "Grid ending",
                "Closing the unprotected remainder after reconnecting.",
            ));
            effects.control = Some(Control::End(true));
        } else {
            self.protect(params, effects);
            if !unprotected.is_zero() {
                let message =
                    "Unprotected partial entry after reconnecting. Check the remaining position.";
                effects.intents.push(notify("Grid paused", message));
                effects.control = Some(Control::Pause(message.into()));
            }
        }
    }

    fn view(&self) -> String {
        serde_json::json!({
            "grid_profit": decimal_to_text(self.grid_profit),
            "completed_rounds": self.completed_rounds,
            "cells": self.cells.iter().map(|cell| serde_json::json!({
                "state": cell.phase, "round": cell.round,
            })).collect::<Vec<_>>(),
        })
        .to_string()
    }

    fn is_stop(&self, key: &str) -> bool {
        self.backstop.as_deref() == Some(key)
            || self
                .cells
                .iter()
                .enumerate()
                .any(|(i, cell)| cell.key(i, "stop") == key)
    }

    fn protect(&mut self, params: &Params, effects: &mut Effects) {
        if self.position.is_zero() || self.backstop.is_some() || self.backstop_disabled {
            return;
        }
        self.backstop_attempt += 1;
        let key = format!("backstop-{}", self.backstop_attempt);
        self.backstop = Some(key.clone());
        effects.intents.push(params.stop(key, Decimal::ZERO));
    }

    fn request_leverage(&mut self, params: &Params) -> Intent {
        self.leverage_attempt += 1;
        self.leverage_pending = true;
        Intent::SetLeverage(SetLeverage {
            key: format!("leverage-{}", self.leverage_attempt),
            market: params.market.clone(),
            leverage: params.leverage,
        })
    }

    fn retry(&mut self, params: &Params, key: &str) -> Option<Intent> {
        if self.leverage_pending
            && key == format!("leverage-{}", self.leverage_attempt)
            && self.leverage_retries < MAX_ATTEMPTS - 1
        {
            self.leverage_retries += 1;
            return Some(self.request_leverage(params));
        }
        let index = key.split_once('-')?.0.parse::<usize>().ok()?;
        self.cells
            .get_mut(index)?
            .retry(index, key, params, self.size)
    }
}

fn repair(replaced: &mut bool, effects: &mut Effects) -> bool {
    if *replaced {
        let message = "The stop was canceled again. The grid will not replace it.";
        effects.intents.push(notify("Grid paused", message));
        effects.control = Some(Control::Pause(message.into()));
        return false;
    }
    *replaced = true;
    effects
        .intents
        .push(notify("Grid stop canceled", "Replacing the stop once."));
    true
}

fn stop_grid(effects: &mut Effects) {
    effects.intents.push(notify(
        "Grid stop triggered",
        "Ending the grid and closing the remaining position.",
    ));
    effects.control = Some(Control::End(true));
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
        state.handle(params, event, effects)?;
        state.note_pause(effects);
        Ok(())
    }
}

impl State {
    fn handle(
        &mut self,
        params: &Params,
        event: &Event,
        effects: &mut Effects,
    ) -> Result<(), String> {
        let state = self;
        match &event.payload {
            EventPayload::Start(start) => {
                if let Some(reason) = state.resume_obstacle() {
                    effects.intents.push(notify("Grid paused", reason.clone()));
                    effects.control = Some(Control::Pause(reason));
                    return Ok(());
                }
                let mark = match params.start_mark(&start.markets) {
                    Ok(mark) => mark,
                    Err(reason) => {
                        effects.intents.push(notify("Grid could not start", reason));
                        effects.control = Some(Control::End(false));
                        return Ok(());
                    }
                };
                state.paused = false;
                state.mark_time = event.time;
                state.outside = mark < params.lower || mark > params.upper;
                state.leverage_retries = 0;
                if matches!(start.cause, StartCause::Resumed) {
                    // The exchange may have removed the position stop.
                    state.protect(params, effects);
                    for (index, cell) in state.cells.iter_mut().enumerate() {
                        // Nothing is on its way any more, so the last request to
                        // cancel this stop has failed.
                        if cell.phase == Phase::CancelingStop && !cell.stop_canceled {
                            cell.attempt = cell.attempt.saturating_add(1);
                            effects.intents.push(cell.cancel(index));
                        }
                        if cell.phase == Phase::Idle
                            || cell.phase == Phase::Opening
                                && cell.inventory.as_ref().is_some_and(|i| i.ended)
                        {
                            cell.reopen(params, mark, event.time);
                        }
                    }
                } else {
                    let plan = params.plan()?;
                    state.size = plan.size;
                    state.cells = plan
                        .lines
                        .windows(2)
                        .map(|line| {
                            let mut cell = Cell {
                                lower: line[0],
                                upper: line[1],
                                round: 1,
                                filled: Decimal::ZERO,
                                net: Decimal::ZERO,
                                stop_canceled: false,
                                exit_missing: false,
                                stop_replaced: false,
                                replacement_key: None,
                                replacement_retries: 0,
                                replacements: 0,
                                rebuilding: false,
                                repartitioning: false,
                                withdraw_attempt: 0,
                                opening_attempt: 0,
                                attempt: 1,
                                phase: Phase::Idle,
                                inventory: None,
                            };
                            cell.reopen(params, mark, event.time);
                            cell
                        })
                        .collect();
                }
                effects.intents.push(state.request_leverage(params));
            }
            EventPayload::Stop(_) => {
                state.paused = true;
                if state.leverage_pending {
                    state.leverage_pending = false;
                    for cell in &mut state.cells {
                        if cell.phase == Phase::Opening {
                            cell.phase = Phase::Idle;
                        }
                    }
                }
            }
            EventPayload::IntentResult(result)
                if state.backstop.as_deref() == Some(&result.key) =>
            {
                if let IntentOutcome::Rejected(rejection) = &result.outcome {
                    if rejection.code == "never-arrived"
                        && state.backstop_retries < MAX_ATTEMPTS - 1
                    {
                        state.backstop_retries += 1;
                        state.backstop = None;
                        state.protect(params, effects);
                    } else {
                        state.backstop = None;
                        state.backstop_disabled = !state.position.is_zero();
                        effects.control = Some(Control::Pause(format!(
                            "Position stop failed: {}",
                            rejection.code
                        )));
                    }
                } else {
                    state.backstop_retries = 0;
                }
            }
            EventPayload::IntentResult(result)
                if let IntentOutcome::Rejected(rejection) = &result.outcome
                    && let Some((index, cell)) =
                        state.cells.iter_mut().enumerate().find(|(_, cell)| {
                            cell.replacement_key.as_deref() == Some(&result.key)
                        }) =>
            {
                if rejection.code == "never-arrived"
                    && cell.replacement_retries < MAX_ATTEMPTS - 1
                    && (cell.phase == Phase::Closing || !cell.filled.is_zero())
                {
                    cell.replacement_retries += 1;
                    cell.replace_stop(index, params, state.size, &mut effects.intents);
                    return Ok(());
                }
                cell.stop_canceled = true;
                cell.stop_replaced = true;
                let message = format!(
                    "{} was refused. End the grid or close the position.",
                    result.key
                );
                effects.intents.push(notify("Grid paused", message.clone()));
                effects.control = Some(Control::Pause(message));
            }
            EventPayload::IntentResult(result) if state.paused => {
                if let IntentOutcome::Rejected(rejection) = &result.outcome {
                    // A pause keeps the exits, so a lost one is sent again. Entries
                    // wait for the resume.
                    if rejection.code == "never-arrived"
                        && (result.key.contains("-close-") || result.key.contains("-cancel-"))
                        && let Some(retry) = state.retry(params, &result.key)
                    {
                        effects.intents.push(retry);
                        return Ok(());
                    }
                    for (index, cell) in state.cells.iter_mut().enumerate() {
                        if cell.phase == Phase::Closing && result.key == cell.key(index, "close") {
                            cell.exit_missing = true;
                        }
                        if cell.phase == Phase::Opening && result.key == cell.key(index, "open") {
                            cell.phase = Phase::Idle;
                            cell.repartitioning = false;
                        }
                    }
                }
            }
            EventPayload::IntentResult(result) => {
                if let IntentOutcome::Rejected(rejection) = &result.outcome {
                    if rejection.code == "withdrawn"
                        && let Some((_, cell)) =
                            state.cells.iter_mut().enumerate().find(|(index, cell)| {
                                cell.repartitioning && result.key == cell.key(*index, "open")
                            })
                    {
                        cell.phase = Phase::Idle;
                        cell.repartitioning = false;
                        return Ok(());
                    }
                    // A stop may already have been canceled on flattening. Only
                    // the stop update permits a new entry, even after this reply.
                    if result.key.contains("-withdraw-")
                        && matches!(rejection.code.as_str(), "order-not-open" | "missing-order")
                    {
                        return Ok(());
                    }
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
                        let message = format!("{}: {}", result.key, rejection.code);
                        for (index, cell) in state.cells.iter_mut().enumerate() {
                            if cell.phase == Phase::Closing
                                && result.key == cell.key(index, "close")
                            {
                                cell.exit_missing = true;
                            }
                            if cell.phase == Phase::Opening && result.key == cell.key(index, "open")
                            {
                                cell.phase = Phase::Idle;
                                effects.intents.push(notify("Grid paused", message.clone()));
                            }
                        }
                        effects.control = Some(Control::Pause(message));
                    }
                } else if state.leverage_pending
                    && result.key == format!("leverage-{}", state.leverage_attempt)
                {
                    state.leverage_pending = false;
                    for (index, cell) in state.cells.iter().enumerate() {
                        if cell.phase == Phase::Opening {
                            effects.intents.push(cell.open(index, params, state.size));
                        }
                    }
                }
            }
            EventPayload::CandleClosed(candle)
                if !state.paused
                    && !state.leverage_pending
                    && candle.close_time > state.mark_time =>
            {
                let price = decimal(&candle.close)?;
                state.note_range(params, price, effects);
                if params.is_on_loss_side(price) {
                    return Ok(());
                }
                for (index, cell) in state.cells.iter_mut().enumerate() {
                    if cell.phase == Phase::Opening
                        && let Some(inventory) = &mut cell.inventory
                        && inventory.ended
                        && inventory.retries < MAX_TOP_UPS
                        && candle.close_time > inventory.placed_at
                    {
                        inventory.limit = params.entry_limit(price);
                        inventory.placed_at = candle.close_time;
                        inventory.ended = false;
                        inventory.retries += 1;
                        cell.opening_attempt += 1;
                        if cell.filled.is_zero() {
                            inventory.stop_attempt = cell.opening_attempt;
                        }
                        effects.intents.push(cell.open(index, params, state.size));
                    } else if cell.phase == Phase::Idle {
                        // It was on the loss side at the last recovery.
                        cell.reopen(params, price, candle.close_time);
                        effects.intents.push(cell.open(index, params, state.size));
                    }
                }
            }
            EventPayload::OrderUpdate(update)
                if matches!(update.status, OrderStatus::Triggered)
                    && state.is_stop(&update.order) =>
            {
                stop_grid(effects);
                return Ok(());
            }
            EventPayload::OrderUpdate(update) if matches!(update.status, OrderStatus::Filled) => {
                for (index, cell) in state.cells.iter_mut().enumerate() {
                    if cell.phase == Phase::Opening
                        && update.order == cell.key(index, "open")
                        && let Some(inventory) = &mut cell.inventory
                    {
                        // Keeper has delivered all fills. A complete cell has
                        // already moved on to its closing leg.
                        inventory.ended = true;
                        if !state.paused {
                            cell.pause_if_exhausted(index, state.size, effects);
                        }
                    }
                }
            }
            EventPayload::Fill(fill) => {
                // A terminal report may retire the current key before its fill
                // arrives. The engine has already checked ownership of the key.
                if fill.order.starts_with("backstop-") || fill.order.contains("-stop-") {
                    stop_grid(effects);
                    return Ok(());
                }
                let amount = decimal(&fill.size)?;
                state.position += if matches!(fill.side, Side::Buy) {
                    amount
                } else {
                    -amount
                };
                if state.position.is_zero() {
                    state.flattened = true;
                    state.backstop_replaced = false;
                    state.backstop_disabled = false;
                }
                state.protect(params, effects);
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
                if state.backstop.as_deref() == Some(&update.order) {
                    state.backstop = None;
                    if update.detail == "reduceOnlyCanceled" {
                        if !state.position.is_zero() {
                            state.protect(params, effects);
                        }
                    } else if update.detail == "canceled" && !state.position.is_zero() {
                        state.backstop_disabled = !repair(&mut state.backstop_replaced, effects);
                        state.protect(params, effects);
                    } else {
                        effects.control = Some(Control::Pause("Position stop was removed".into()));
                    }
                }
                for (index, cell) in state.cells.iter_mut().enumerate() {
                    effects
                        .intents
                        .extend(cell.release_stop(index, &update.order, &update.detail));
                    if cell.repartitioning && update.order == cell.key(index, "open") {
                        cell.repartitioning = false;
                        cell.phase = Phase::Idle;
                        continue;
                    }
                    if cell.refused_inventory(index, &update.order, &update.detail) {
                        continue;
                    }
                    // A partial IOC arms its child immediately. A resting
                    // parent canceled on pause takes its dormant child with it.
                    let active_ioc = cell.inventory.is_some()
                        && !cell.filled.is_zero()
                        && !cell.rebuilding
                        && matches!(cell.phase, Phase::Opening | Phase::Idle);
                    if update.detail == "canceled"
                        && update.order == cell.key(index, "stop")
                        && (active_ioc
                            || cell.phase == Phase::Closing
                            || (cell.phase == Phase::Opening
                                && !state.paused
                                && !cell.repartitioning))
                    {
                        cell.stop_canceled = true;
                        let replace = repair(&mut cell.stop_replaced, effects);
                        if replace && (cell.phase == Phase::Closing || active_ioc) {
                            cell.replace_stop(index, params, state.size, &mut effects.intents);
                        } else if replace && !state.paused {
                            cell.rebuilding = true;
                            effects.intents.push(Intent::CancelOrder(CancelOrder {
                                key: format!(
                                    "{index}-{}-withdraw-{}",
                                    cell.round, cell.opening_attempt
                                ),
                                order: cell.key(index, "open"),
                            }));
                        }
                        continue;
                    }
                    if cell.rebuilding && update.order == cell.key(index, "open") {
                        cell.rebuilding = false;
                        if !cell.filled.is_zero() {
                            cell.phase = Phase::Idle;
                            effects.control = Some(Control::Pause(
                                "Entry filled during stop replacement".into(),
                            ));
                        } else if !state.paused {
                            cell.opening_attempt += 1;
                            cell.stop_canceled = false;
                            effects.intents.push(cell.open(index, params, state.size));
                        } else {
                            cell.phase = Phase::Idle;
                        }
                        continue;
                    }
                    if cell.canceled(index, &update.order, &update.detail) && !state.paused {
                        let message =
                            format!("Order {} ended early: {}", update.order, update.detail);
                        if update.detail == "marginCanceled"
                            || update.detail == "perpMarginRejected"
                        {
                            effects.intents.push(notify("Grid paused", message.clone()));
                        }
                        effects.control = Some(Control::Pause(message));
                    }
                }
            }
            _ => return Ok(()),
        }
        for (index, cell) in state.cells.iter_mut().enumerate() {
            if cell.phase == Phase::CancelingStop && cell.stop_canceled {
                cell.round += 1;
                cell.stop_canceled = false;
                cell.exit_missing = false;
                cell.stop_replaced = false;
                cell.replacement_key = None;
                cell.replacement_retries = 0;
                cell.replacements = 0;
                cell.rebuilding = false;
                cell.opening_attempt = 1;
                cell.withdraw_attempt = 0;
                cell.inventory = None;
                cell.attempt = 1;
                if state.paused {
                    cell.phase = Phase::Idle;
                } else {
                    cell.phase = Phase::Opening;
                    if !state.leverage_pending {
                        effects.intents.push(cell.open(index, params, state.size));
                    }
                }
            }
        }
        effects.view = Some(state.view());
        Ok(())
    }
}
