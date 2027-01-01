//! What a deployment has done and what it may still turn into: positions, money,
//! open orders and the reasons it is paused.
//!
//! A [`Ledger`] is a fold over the deployment's event log, plus what became of
//! its writes. It is stored after every event together with the position it has
//! reached, so after a crash it goes on from there.
//!
//! Hyperliquid is right about positions and orders, not this. Comparing the two
//! is the job of reconciliation.

use std::collections::{BTreeMap, BTreeSet};

use keeper_events::{
    Decimal, Event, EventPayload, Fill, IntentKey, OrderKind, OrderStatus, OrderUpdate, PlaceOrder,
    RejectedBy, Rejection, Side, Start, TimeInForce, Timer, Timestamp, decimal,
};
use keeper_hyperliquid::Cloid;
use serde::{Deserialize, Serialize};

/// How long to wait before cancelling an order again that Hyperliquid refused to
/// cancel. The refusal may be temporary, such as a rate limit.
const RETRY_MS: u64 = 10_000;

/// Names one pause or one engagement of the kill switch. Random, so that nobody
/// can have a command signed for one that is still to come.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct StopId(pub [u8; 16]);

impl StopId {
    /// # Panics
    ///
    /// If the operating system has no random numbers. Nothing works then.
    pub(crate) fn random() -> Self {
        let mut bytes = [0; 16];
        getrandom::fill(&mut bytes).expect("the operating system gives random numbers");
        Self(bytes)
    }
}

impl From<StopId> for String {
    fn from(id: StopId) -> Self {
        hex::encode(id.0)
    }
}

impl TryFrom<String> for StopId {
    type Error = hex::FromHexError;

    fn try_from(text: String) -> Result<Self, hex::FromHexError> {
        let mut bytes = [0; 16];
        hex::decode_to_slice(text, &mut bytes)?;
        Ok(Self(bytes))
    }
}

/// `PauseReason` of `protocol/proto/sigla/keeper/status/v1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PauseReason {
    /// The strategy asked for it.
    StrategyRequested,
    /// Someone asked for it.
    Requested,
    /// Hyperliquid has other positions or orders than this ledger leads to.
    PositionMismatch,
    /// An evaluation failed.
    StrategyFailed,
    /// The equity fell as far as the envelope allows.
    DrawdownLimit,
    /// The kill switch was engaged. Its release does not end the pause.
    KillSwitch,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PauseCause {
    pub reason: PauseReason,
    /// For people.
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pause {
    /// Names it. New with every pause and every new reason.
    pub id: StopId,
    /// Every reason since the deployment last ran, without repeats, the latest
    /// last.
    pub causes: Vec<PauseCause>,
    pub changed_at: Timestamp,
    /// Position in the log at that time. A start before it does not end it.
    after: u64,
}

/// What to send to Hyperliquid. It is complete: whoever sends it needs nothing
/// from the ledger.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Write {
    /// Its client order id is the id of the write.
    Place(PlaceOrder),
    /// Replaces an open order. The client order id stays.
    Modify {
        #[serde(with = "crate::cloid::text")]
        order: Cloid,
        to: PlaceOrder,
    },
    Cancel {
        #[serde(with = "crate::cloid::text")]
        order: Cloid,
        /// The key of the order.
        key: IntentKey,
        market: String,
    },
    SetLeverage {
        market: String,
        leverage: u32,
    },
}

impl Write {
    /// Whether it can only make risk smaller. Such writes go before all others,
    /// and nothing holds them back.
    #[must_use]
    pub const fn reduces_risk(&self) -> bool {
        match self {
            Self::Place(order) | Self::Modify { to: order, .. } => order.reduce_only,
            Self::Cancel { .. } => true,
            Self::SetLeverage { .. } => false,
        }
    }
}

/// Whether an order can be open for any time, resting or waiting for its trigger.
pub(crate) const fn rests(order: &PlaceOrder) -> bool {
    match &order.kind {
        OrderKind::Limit(limit) => !matches!(limit.time_in_force, TimeInForce::Ioc),
        OrderKind::Trigger(_) => true,
    }
}

/// A position with what it cost. Closing takes cost away in proportion.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Holding {
    /// Negative for short.
    #[serde(with = "decimal")]
    pub size: Decimal,
    /// Price times size over what is still held. Never negative.
    #[serde(with = "decimal")]
    pub cost: Decimal,
}

impl Holding {
    #[must_use]
    pub fn entry_price(&self) -> Option<Decimal> {
        (!self.size.is_zero()).then(|| self.cost / self.size.abs())
    }

    /// Takes in a trade and gives the profit it realized.
    pub(crate) fn trade(&mut self, side: Side, size: Decimal, price: Decimal) -> Decimal {
        let direction = match side {
            Side::Buy => Decimal::ONE,
            Side::Sell => Decimal::NEGATIVE_ONE,
        };
        let mut opened = size;
        let mut realized = Decimal::ZERO;
        if self.size * direction < Decimal::ZERO {
            let closed = size.min(self.size.abs());
            let cost = if closed == self.size.abs() {
                self.cost
            } else {
                self.cost * closed / self.size.abs()
            };
            // Closing a long is a sale, and closing a short a purchase.
            realized = (cost - price * closed) * direction;
            self.size += closed * direction;
            self.cost -= cost;
            opened -= closed;
        }
        self.size += opened * direction;
        self.cost += opened * price;
        realized
    }

    pub(crate) fn unrealized(&self, price: Decimal) -> Decimal {
        if self.size.is_sign_negative() {
            self.cost + self.size * price
        } else {
            self.size * price - self.cost
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarketState {
    pub holding: Holding,
    #[serde(default)]
    pub(crate) class: Option<keeper_events::MarketClass>,
    /// The latest price seen: a mark price or the close of a candle.
    #[serde(with = "decimal::option")]
    pub price: Option<Decimal>,
    /// When it had that price.
    price_at: Timestamp,
    /// Absent in ledgers saved before the engine could close a position.
    pub(crate) size_decimals: Option<u32>,
    /// The position was taken over from Hyperliquid at this time, and has all
    /// fills up to then.
    position_as_of: Timestamp,
    /// The highest leverage Hyperliquid allows. `None` where there is none.
    pub(crate) max_leverage: Option<u32>,
    /// What Hyperliquid confirmed since the latest start.
    pub(crate) leverage: Option<u32>,
    /// What it is about to become, if a change was allowed and not answered yet.
    pub(crate) pending_leverage: Option<u32>,
}

impl MarketState {
    /// The time of the mark or candle close currently used for this market.
    #[must_use]
    pub const fn price_at(&self) -> Timestamp {
        self.price_at
    }

    /// Whether the leverage is confirmed, or there is none.
    pub(crate) const fn is_leverage_known(&self) -> bool {
        self.max_leverage.is_none() || self.leverage.is_some() && self.pending_leverage.is_none()
    }

    /// The least it may be. That takes the most margin.
    fn least_leverage(&self) -> u32 {
        let leverage = self.leverage.unwrap_or(1);
        self.pending_leverage
            .map_or(leverage, |pending| pending.min(leverage))
    }

    /// The leverage Hyperliquid confirmed since the latest start. `None` while a
    /// change of it is on its way.
    #[must_use]
    pub fn confirmed_leverage(&self) -> Option<u32> {
        self.leverage.filter(|_| self.pending_leverage.is_none())
    }

    fn unrealized(&self) -> Decimal {
        self.price
            .map_or(Decimal::ZERO, |price| self.holding.unrealized(price))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Stage {
    /// Not sent yet.
    Pending,
    /// Sent, and not known to exist.
    Sent,
    /// Hyperliquid has it.
    Placed,
    /// Its trigger price was reached.
    Triggered,
}

/// A change of an order that was allowed and not answered yet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Change {
    #[serde(with = "crate::cloid::text")]
    write: Cloid,
    to: PlaceOrder,
    /// The strategy did not name a size: it stays what is left of the order.
    keeps_size: bool,
}

/// An order that is open or may become so, or that is over but has fills missing.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Order {
    #[serde(with = "crate::cloid::text")]
    pub cloid: Cloid,
    /// As it is now. The size is what is not filled yet.
    pub terms: PlaceOrder,
    /// A dormant stop remains on the book even if the position goes flat.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    waiting_for: Option<IntentKey>,
    pub(crate) stage: Stage,
    /// Only one at a time. With two, nobody could tell which came last.
    pub(crate) change: Option<Change>,
    /// This much was filled, but the fills are not here yet.
    #[serde(with = "decimal")]
    pub(crate) missing: Decimal,
    /// A live cancellation or IOC may have traded only part of its size.
    /// Keep the remainder until a comparison begun after the terminal report.
    #[serde(default)]
    pub(crate) awaiting_comparison: bool,
    /// A cancellation during recovery needs the order's terminal report
    /// even when a restart separates the answer from that report.
    #[serde(default)]
    pub(crate) recovery_cancel: bool,
    /// Nothing more will happen to it, apart from missing fills.
    over: bool,
    /// How often the engine itself has tried to cancel it.
    withdrawals: u32,
    /// The engine's cancellation is on its way.
    withdrawing: bool,
    /// The engine does not try to cancel it before this time.
    retry_at: Timestamp,
    /// The strategy was told that it does not exist.
    stray: bool,
}

impl Order {
    /// Whether Hyperliquid has it for sure. Otherwise it may still be on its way.
    #[must_use]
    pub const fn is_placed(&self) -> bool {
        matches!(self.stage, Stage::Placed | Stage::Triggered)
    }

    pub(crate) fn armed(&self) -> bool {
        self.stage == Stage::Placed && !self.waiting_for_parent() && self.protects()
    }

    pub(crate) fn protects(&self) -> bool {
        self.terms.reduce_only
            && matches!(&self.terms.kind, OrderKind::Trigger(trigger)
            if trigger.direction == keeper_events::TriggerDirection::StopLoss)
    }

    /// Whether the stop still needs its parent to fill before it can trigger.
    #[must_use]
    pub const fn waiting_for_parent(&self) -> bool {
        self.waiting_for.is_some()
    }

    pub(crate) fn activate(&mut self) {
        self.waiting_for = None;
    }

    pub(crate) const fn is_over(&self) -> bool {
        self.over
    }

    const fn new(cloid: Cloid, terms: PlaceOrder) -> Self {
        Self {
            cloid,
            terms,
            waiting_for: None,
            stage: Stage::Pending,
            change: None,
            missing: Decimal::ZERO,
            awaiting_comparison: false,
            recovery_cancel: false,
            over: false,
            withdrawals: 0,
            withdrawing: false,
            retry_at: 0,
            stray: false,
        }
    }

    pub(crate) fn observe_size(&mut self, remaining: Decimal) {
        if remaining < self.terms.size {
            self.missing += self.terms.size - remaining;
            self.terms.size = remaining;
        }
    }

    pub(crate) fn accounted_for(&self) -> bool {
        self.over && self.missing.is_zero() && self.terms.size.is_zero()
    }

    /// The most that filling it can cost. `None` if there is no telling.
    fn worst_cost(&self, market_price: Option<Decimal>) -> Option<Decimal> {
        std::iter::once(&self.terms)
            .chain(self.change.iter().map(|change| &change.to))
            .map(|terms| {
                let (limit, trigger) = match &terms.kind {
                    OrderKind::Limit(limit) => (limit.price, None),
                    OrderKind::Trigger(trigger) => {
                        (trigger.limit_price?, Some(trigger.trigger_price))
                    }
                };
                let price = match terms.side {
                    Side::Buy => limit,
                    // Its limit is the least it sells for. The market may pay
                    // more, now or when the trigger price is reached.
                    Side::Sell => limit.max(market_price?).max(trigger.unwrap_or(limit)),
                };
                terms.size.checked_add(self.missing)?.checked_mul(price)
            })
            .try_fold(Decimal::ZERO, |worst, cost| Some(worst.max(cost?)))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ledger {
    /// Position of the latest event that is part of this.
    pub(crate) cursor: u64,
    /// Position and time of the latest start.
    pub(crate) started: u64,
    pub(crate) started_at: Timestamp,
    /// Time of the first one.
    deployed_at: Timestamp,
    pub(crate) pause: Option<Pause>,
    #[serde(default)]
    pub(crate) ended_at: Option<Timestamp>,
    #[serde(default)]
    pub(crate) ending: Option<crate::engine::Ending>,
    #[serde(default)]
    pub(crate) previous_ends: Vec<crate::engine::EndReceipt>,
    /// The id of the last pause. Stays when the deployment goes on.
    last_pause: Option<StopId>,
    /// The latest engagement of the kill switch that has paused this, or that was over
    /// before the start. While the kill switch has a later one, a pause is missing.
    pub(crate) engagement: Option<StopId>,
    pub(crate) markets: BTreeMap<String, MarketState>,
    pub(crate) orders: BTreeMap<IntentKey, Order>,
    /// Applied to the book already, but still owed to the strategy. The order
    /// stays in the book until every fill or untraded remainder is accounted for.
    #[serde(default, alias = "deferred_iocs")]
    deferred_terminals: BTreeMap<IntentKey, OrderUpdate>,
    /// A canceled child must follow the parent's delayed terminal report.
    #[serde(default)]
    deferred_children: BTreeMap<IntentKey, IntentKey>,
    /// Retained after settlement so late fills can still be routed.
    #[serde(default)]
    pub(crate) order_ids: BTreeMap<IntentKey, u64>,
    #[serde(default)]
    address_requests: u64,
    #[serde(default)]
    pending_address_requests: u64,
    /// Before fees and funding.
    #[serde(with = "decimal")]
    pub realized_pnl: Decimal,
    /// Builder fee included.
    #[serde(with = "decimal")]
    pub fees: Decimal,
    /// Positive if more was received than paid.
    #[serde(with = "decimal")]
    pub funding: Decimal,
    /// The time of the latest payment in `funding`.
    #[serde(default)]
    last_funding_at: Option<Timestamp>,
    /// Simulated backstop settlements, separate from strategy fills.
    #[serde(default)]
    pub liquidations: u64,
    #[serde(default, with = "decimal")]
    pub forfeited_margin: Decimal,
    /// Sum of price times size over all fills.
    #[serde(with = "decimal")]
    pub traded: Decimal,
    pub fills: u64,
    pub last_fill_at: Option<Timestamp>,
    /// The most the equity has ever been.
    #[serde(with = "decimal")]
    peak: Decimal,
    /// Once true, always true.
    pub(crate) drawdown_reached: bool,
    /// Orders that exist although the strategy was told that they do not.
    strays: BTreeSet<IntentKey>,
    /// Timers whose event the strategy failed on.
    pub(crate) lost_timers: Vec<Timer>,
}

impl Ledger {
    pub(crate) fn new(allocated: Decimal) -> Self {
        Self {
            cursor: 0,
            started: 0,
            started_at: 0,
            deployed_at: 0,
            pause: None,
            ended_at: None,
            ending: None,
            previous_ends: Vec::new(),
            last_pause: None,
            engagement: None,
            markets: BTreeMap::new(),
            orders: BTreeMap::new(),
            deferred_terminals: BTreeMap::new(),
            deferred_children: BTreeMap::new(),
            order_ids: BTreeMap::new(),
            address_requests: 0,
            pending_address_requests: 0,
            realized_pnl: Decimal::ZERO,
            fees: Decimal::ZERO,
            funding: Decimal::ZERO,
            last_funding_at: None,
            liquidations: 0,
            forfeited_margin: Decimal::ZERO,
            traded: Decimal::ZERO,
            fills: 0,
            last_fill_at: None,
            peak: allocated,
            drawdown_reached: false,
            strays: BTreeSet::new(),
            lost_timers: Vec::new(),
        }
    }

    /// The latest request to end and what became of it.
    #[must_use]
    pub fn end_receipt(&self) -> Option<&crate::engine::EndReceipt> {
        self.ending.as_ref().map(|end| &end.receipt)
    }

    /// Whether it is paused because Hyperliquid has other positions or orders.
    #[must_use]
    pub fn has_position_mismatch(&self) -> bool {
        self.pause().is_some_and(|pause| {
            pause
                .causes
                .iter()
                .any(|cause| cause.reason == PauseReason::PositionMismatch)
        })
    }

    /// Set while the deployment is paused.
    #[must_use]
    pub const fn pause(&self) -> Option<&Pause> {
        self.pause.as_ref()
    }

    /// Names the last pause, also after it has ended. `None` if there never was one.
    #[must_use]
    pub const fn last_pause(&self) -> Option<StopId> {
        self.last_pause
    }

    /// When the deployment was started for the first time.
    #[must_use]
    pub const fn deployed_at(&self) -> Timestamp {
        self.deployed_at
    }

    /// When it ended.
    #[must_use]
    pub const fn ended_at(&self) -> Option<Timestamp> {
        self.ended_at
    }

    /// From when on a funding payment can be missing. Includes the latest one it
    /// has: another market may have been paid at the same time.
    #[must_use]
    pub fn funding_known_until(&self) -> Timestamp {
        self.last_funding_at.unwrap_or(self.deployed_at)
    }

    /// Whether a funding payment on `market` at `time` was for the position of this
    /// deployment. What the user does with a position it left behind is not.
    #[must_use]
    pub fn owns_funding(&self, market: &str, time: Timestamp) -> bool {
        self.markets.contains_key(market)
            && time >= self.deployed_at
            && self.ended_at.is_none_or(|ended| time <= ended)
    }

    /// When it was last started, resumed or paused, or got another reason to be
    /// paused, or when it ended.
    #[must_use]
    pub fn standing_since(&self) -> Timestamp {
        if let Some(ended) = self.ended_at {
            return ended;
        }
        self.pause
            .as_ref()
            .map_or(self.started_at, |pause| pause.changed_at)
    }

    /// Whether the equity ever fell to the limit. Such a deployment never runs
    /// again.
    #[must_use]
    pub const fn drawdown_reached(&self) -> bool {
        self.drawdown_reached
    }

    /// Positions and prices by market.
    #[must_use]
    pub const fn markets(&self) -> &BTreeMap<String, MarketState> {
        &self.markets
    }

    /// The venue's id, including for a finished order.
    #[must_use]
    pub fn order_id(&self, key: &IntentKey) -> Option<u64> {
        self.order_ids.get(key).copied()
    }

    /// Address quota used by this deployment's confirmed order submissions.
    /// One per leg, including orders Hyperliquid refused.
    #[must_use]
    pub const fn address_requests(&self) -> u64 {
        self.address_requests
    }

    /// Orders handed out whose arrival is still uncertain.
    #[must_use]
    pub const fn pending_address_requests(&self) -> u64 {
        self.pending_address_requests
    }

    /// Orders that are open at Hyperliquid, or may be.
    pub fn open_orders(&self) -> impl Iterator<Item = &Order> {
        self.orders
            .values()
            .filter(|order| rests(&order.terms) && !order.is_over())
    }

    /// Orders that were sent and may be at Hyperliquid, or may still get there. Not
    /// those that are over, and not those that never went out.
    pub fn sent_orders(&self) -> impl Iterator<Item = &Order> {
        self.orders
            .values()
            .filter(|order| order.stage != Stage::Pending && !order.is_over())
    }

    /// Ended orders whose unreported fills may still affect the position.
    pub fn awaiting_comparison(&self) -> impl Iterator<Item = &IntentKey> {
        self.orders
            .iter()
            .filter(|(_, order)| order.awaiting_comparison)
            .map(|(key, _)| key)
    }

    /// The margin the deployment needs if everything fills that can. `None` if
    /// there is no telling.
    pub(crate) fn worst_margin(&self) -> Option<Decimal> {
        self.markets
            .iter()
            .try_fold(Decimal::ZERO, |total, (name, market)| {
                let (mut long, mut short) = if market.holding.size.is_sign_negative() {
                    (Decimal::ZERO, market.holding.cost)
                } else {
                    (market.holding.cost, Decimal::ZERO)
                };
                for order in self.orders.values() {
                    if order.terms.market == *name && !order.terms.reduce_only {
                        let side = match order.terms.side {
                            Side::Buy => &mut long,
                            Side::Sell => &mut short,
                        };
                        *side = side.checked_add(order.worst_cost(market.price)?)?;
                    }
                }
                total.checked_add(long.max(short) / Decimal::from(market.least_leverage()))
            })
    }

    /// What the deployment is worth now, given what it was allocated.
    #[must_use]
    pub fn equity(&self, allocated: Decimal) -> Decimal {
        let unrealized: Decimal = self.markets.values().map(MarketState::unrealized).sum();
        allocated + self.realized_pnl - self.fees + self.funding - self.forfeited_margin
            + unrealized
    }

    /// Follows the equity and tells whether it has just fallen to the limit.
    pub(crate) fn check_drawdown(
        &mut self,
        allocated: Decimal,
        max_percent: Decimal,
        execution: Option<&Fill>,
    ) -> bool {
        let mut equity = self.equity(allocated);
        if let Some(fill) = execution
            && let Some(market) = self.markets.get(&fill.market)
            && fill.time >= market.price_at
        {
            equity += market.holding.unrealized(fill.price) - market.unrealized();
        }
        self.peak = self.peak.max(equity);
        let reached = equity * Decimal::ONE_HUNDRED
            <= self.peak * (Decimal::ONE_HUNDRED - max_percent)
            && !self.drawdown_reached;
        self.drawdown_reached |= reached;
        reached
    }

    pub(crate) fn control(&mut self, control: &crate::Control, now: Timestamp) {
        let reason = match control {
            crate::Control::Pause(reason) => reason.clone(),
            crate::Control::End { close_position } => {
                self.ending = Some(crate::engine::Ending::new(
                    None,
                    *close_position,
                    self.cursor,
                ));
                self.hurry_withdrawals();
                "ending".into()
            }
        };
        self.add_pause(self.cursor, now, PauseReason::StrategyRequested, reason);
    }

    /// Adds a reason to pause. Tells whether that changed anything.
    ///
    /// A request and the kill switch always count as a new pause: whoever stops
    /// something must be able to rely on it that no command signed earlier ends it.
    pub(crate) fn add_pause(
        &mut self,
        after: u64,
        now: Timestamp,
        reason: PauseReason,
        message: String,
    ) -> bool {
        if self.ended_at.is_some() {
            return false;
        }
        let mut causes = self
            .pause
            .take_if(|pause| {
                matches!(reason, PauseReason::Requested | PauseReason::KillSwitch)
                    || pause.causes.iter().all(|cause| cause.reason != reason)
            })
            .map_or_else(Vec::new, |pause| pause.causes);
        if self.pause.is_some() {
            return false;
        }
        causes.retain(|cause| cause.reason != reason);
        causes.push(PauseCause { reason, message });
        let id = StopId::random();
        self.last_pause = Some(id);
        self.pause = Some(Pause {
            id,
            causes,
            changed_at: now,
            after,
        });
        self.hurry_withdrawals();
        true
    }

    /// Does not make the next cancellations wait for earlier attempts.
    pub(crate) fn hurry_withdrawals(&mut self) {
        for order in self.orders.values_mut() {
            order.retry_at = 0;
        }
    }

    /// Takes over a pause that could not be stored. Reasons that only the store knows of
    /// stay.
    pub(crate) fn keep_pause_of(&mut self, other: &Self) {
        if other
            .pause
            .as_ref()
            .is_some_and(|pause| pause.after >= self.started)
        {
            let known = self
                .pause
                .take()
                .map_or_else(Vec::new, |pause| pause.causes);
            self.pause.clone_from(&other.pause);
            if let Some(pause) = &mut self.pause {
                let is_new = |cause: &PauseCause| {
                    let mut causes = pause.causes.iter();
                    causes.all(|other| other.reason != cause.reason)
                };
                let known: Vec<_> = known.into_iter().filter(is_new).collect();
                pause.causes.splice(0..0, known);
            }
            self.last_pause = other.last_pause;
            self.engagement = other.engagement;
        }
        self.drawdown_reached |= other.drawdown_reached;
    }

    /// Takes in what happened.
    pub(crate) fn apply(&mut self, event: &Event) {
        match &event.payload {
            EventPayload::Start(start) => self.start(event.seq, event.time, start),
            EventPayload::CandleClosed(candle) => {
                self.set_price(&candle.market, candle.close, candle.close_time);
            }
            EventPayload::Quote(quote) => {
                self.set_price(&quote.market, quote.mark_price, event.time);
            }
            EventPayload::OrderUpdate(update) => {
                if update.status.is_final() {
                    self.deferred_terminals.remove(&update.order);
                    self.deferred_children.remove(&update.order);
                }
                self.order_update(update);
            }
            EventPayload::Fill(fill) => self.fill(fill),
            EventPayload::Funding(funding) => {
                self.funding += funding.amount;
                self.last_funding_at = self.last_funding_at.max(Some(funding.time));
            }
            EventPayload::Liquidation(exit) => {
                if let Some(market) = self.markets.get_mut(&exit.market) {
                    market.holding = Holding::default();
                    self.realized_pnl += exit.gross_pnl;
                    self.forfeited_margin += exit.forfeited_margin;
                    self.liquidations += 1;
                    self.add_pause(
                        event.seq,
                        event.time,
                        PauseReason::PositionMismatch,
                        format!("{} was liquidated. The position is now flat.", exit.market),
                    );
                }
            }
            EventPayload::Reconciled { markets, .. } => {
                for market in markets {
                    if let Some(mark) = market.mark_price {
                        self.set_price(&market.market, mark, event.time);
                    }
                }
            }
            EventPayload::Stop(_)
            | EventPayload::IntentResult(_)
            | EventPayload::TimerFired(_)
            | EventPayload::TimerMissed(_) => {}
        }
        self.cursor = event.seq;
    }

    /// Ignores what is older than the price it has: history may be told again.
    pub(crate) fn set_price(&mut self, market: &str, price: Decimal, time: Timestamp) {
        if let Some(market) = self.markets.get_mut(market)
            && time >= market.price_at
        {
            market.price = Some(price);
            market.price_at = time;
        }
    }

    fn start(&mut self, seq: u64, time: Timestamp, start: &Start) {
        if self.started == 0 {
            self.deployed_at = time;
        }
        self.started = seq;
        self.started_at = time;
        self.pause.take_if(|pause| pause.after < seq);
        self.lost_timers.clear();
        for info in &start.markets {
            let reported = start
                .positions
                .iter()
                .find(|position| position.market == info.market)
                .map(|position| Holding {
                    size: position.size,
                    cost: position.size.abs() * position.entry_price,
                })
                .unwrap_or_default();
            let market = self
                .markets
                .entry(info.market.clone())
                .or_insert(MarketState {
                    holding: Holding::default(),
                    class: Some(info.class),
                    price: None,
                    price_at: 0,
                    size_decimals: Some(info.size_decimals),
                    position_as_of: 0,
                    max_leverage: None,
                    leverage: None,
                    pending_leverage: None,
                });
            market.class = Some(info.class);
            market.max_leverage = info.max_leverage;
            market.size_decimals = Some(info.size_decimals);
            if let Some(price) = info.mark_price
                && time >= market.price_at
            {
                market.price = Some(price);
                market.price_at = time;
            }
            // The user may have changed it during a pause.
            market.leverage = None;
            if market.holding.size != reported.size {
                // The user traded by hand. That counts as done at the latest
                // price, or the equity would jump for no reason.
                let before = market.unrealized();
                market.holding = reported;
                market.position_as_of = time;
                self.realized_pnl += before - market.unrealized();
            }
        }
    }

    pub(crate) fn has_deferred_terminal(&self, key: &IntentKey) -> bool {
        self.deferred_terminals.contains_key(key)
    }

    pub(crate) fn awaiting_entry_cancellation(&self, update: &OrderUpdate) -> bool {
        let key = &update.order;
        if self
            .orders
            .get(key)
            .and_then(|order| order.waiting_for.as_ref())
            .is_some_and(|parent| self.deferred_terminals.contains_key(parent))
        {
            return true;
        }
        self.orders.get(key).is_some_and(|order| {
            !order.is_over()
                && !order.terms.reduce_only
                && (self.order_ids.contains_key(key)
                    || !order.missing.is_zero()
                    || update.remaining_size < order.terms.size)
        })
    }

    pub(crate) fn is_opening_ioc(&self, key: &IntentKey) -> bool {
        self.orders.get(key).is_some_and(|order| {
            !order.is_over() && !order.terms.reduce_only && !rests(&order.terms)
        })
    }

    /// Keep the original report, including its exchange time and size. The
    /// stop must become active immediately, even when the fills come later.
    pub(crate) fn defer_terminal(&mut self, update: &OrderUpdate) {
        if let Some(parent) = self
            .orders
            .get(&update.order)
            .and_then(|order| order.waiting_for.as_ref())
        {
            self.deferred_children
                .insert(update.order.clone(), parent.clone());
        }
        self.order_update(update);
        self.deferred_terminals
            .insert(update.order.clone(), update.clone());
    }

    pub(crate) fn ready_terminal(&self) -> Option<&OrderUpdate> {
        self.deferred_terminals.values().find(|update| {
            !self.orders.contains_key(&update.order)
                && self
                    .deferred_children
                    .get(&update.order)
                    .is_none_or(|parent| !self.deferred_terminals.contains_key(parent))
        })
    }

    fn order_update(&mut self, update: &OrderUpdate) {
        let Some(order) = self.orders.get_mut(&update.order) else {
            return;
        };
        if order.is_over() {
            return;
        }
        let activates = update.status == OrderStatus::Filled
            || (update.status == OrderStatus::Canceled
                && update.remaining_size < order.terms.size
                && !rests(&order.terms));
        let child = order
            .terms
            .attached_stop
            .as_ref()
            .map(|stop| stop.key.clone());
        match update.status {
            OrderStatus::Open | OrderStatus::Triggered => {
                order.observe_size(update.remaining_size);
                if order.stage == Stage::Triggered {
                    return;
                }
                order.stage = if update.status == OrderStatus::Triggered {
                    Stage::Triggered
                } else {
                    Stage::Placed
                };
            }
            OrderStatus::Filled | OrderStatus::Canceled | OrderStatus::Rejected => {
                let partial_ioc = update.status == OrderStatus::Filled && !rests(&order.terms);
                order.awaiting_comparison = (partial_ioc
                    || (update.status == OrderStatus::Canceled && !order.terms.reduce_only))
                    && self.order_ids.contains_key(&update.order)
                    && !order.terms.size.is_zero();
                if !partial_ioc || !order.awaiting_comparison {
                    order.observe_size(update.remaining_size);
                }
                if !order.awaiting_comparison {
                    order.terms.size = Decimal::ZERO;
                }
                order.change = None;
                order.over = true;
                if order.accounted_for() {
                    self.orders.remove(&update.order);
                }
            }
        }
        if activates
            && let Some(key) = child
            && let Some(stop) = self.orders.get_mut(&key)
        {
            stop.activate();
        }
    }

    fn fill(&mut self, fill: &Fill) {
        if let Some(market) = self.markets.get_mut(&fill.market)
            && fill.time > market.position_as_of
        {
            self.realized_pnl += market.holding.trade(fill.side, fill.size, fill.price);
        }
        let value = fill.price * fill.size;
        // Spot fees are taken in the coin that was bought.
        self.fees += if fill.fee_token == "USDC" {
            fill.fee
        } else {
            fill.fee * fill.price
        };
        self.traded += value;
        self.fills += 1;
        self.last_fill_at = self.last_fill_at.max(Some(fill.time));

        if let Some(order) = self.orders.get_mut(&fill.order) {
            // A book read has no exchange timestamp. Count the reported size
            // against the gap first, then against the remainder, even when a
            // single fill spans both or the reports arrive out of order.
            let accounted = order.missing.min(fill.size);
            order.missing -= accounted;
            order.terms.size = (order.terms.size - (fill.size - accounted)).max(Decimal::ZERO);
            let activates = order.terms.size.is_zero() || !rests(&order.terms);
            let child = order
                .terms
                .attached_stop
                .as_ref()
                .map(|stop| stop.key.clone());
            if order.accounted_for() {
                self.orders.remove(&fill.order);
            }
            if activates
                && let Some(key) = child
                && let Some(child) = self.orders.get_mut(&key)
            {
                child.activate();
            }
        }
    }

    /// Takes in a write that was allowed.
    ///
    /// `keeps_size` says that a change does not name a size.
    pub(crate) fn add_write(
        &mut self,
        cloid: Cloid,
        attached_cloid: Option<Cloid>,
        write: &Write,
        keeps_size: bool,
    ) {
        match write {
            Write::Place(terms) => {
                if let Some(child) = terms.attached_order() {
                    let mut stop =
                        Order::new(attached_cloid.expect("a stop has its own id"), child);
                    stop.waiting_for = Some(terms.key.clone());
                    self.orders.insert(stop.terms.key.clone(), stop);
                }
                let order = Order::new(cloid, terms.clone());
                self.orders.insert(terms.key.clone(), order);
            }
            Write::Modify { to, .. } => {
                if let Some(order) = self.orders.get_mut(&to.key) {
                    order.change = Some(Change {
                        write: cloid,
                        to: to.clone(),
                        keeps_size,
                    });
                }
            }
            Write::SetLeverage { market, leverage } => {
                if let Some(market) = self.markets.get_mut(market) {
                    market.pending_leverage = Some(*leverage);
                }
            }
            Write::Cancel { .. } => {}
        }
    }

    /// Brings a write up to date right before it is sent: a change that names no
    /// size must not bring back what was filled in the meantime.
    pub(crate) fn update_write(&mut self, write: &mut Write) {
        if let Write::Modify { to, .. } = write
            && let Some(order) = self.orders.get_mut(&to.key)
            && let Some(change) = order.change.as_mut().filter(|change| change.keeps_size)
        {
            to.size = order.terms.size;
            change.to.size = order.terms.size;
        }
    }

    pub(crate) fn mark_sent(&mut self, write: &Write) {
        if let Write::Place(terms) = write {
            self.pending_address_requests += 1 + u64::from(terms.attached_stop.is_some());
            for key in terms.order_keys() {
                if let Some(order) = self.orders.get_mut(key) {
                    order.stage = Stage::Sent;
                }
            }
        }
    }

    /// Takes in an order that exists although the strategy was told that it does
    /// not. It counts for the gate, and is cancelled as soon as possible. Tells
    /// whether that is news.
    pub(crate) fn add_stray(&mut self, cloid: Cloid, terms: &PlaceOrder) -> bool {
        let new = self.strays.insert(terms.key.clone());
        if new {
            let mut order = Order::new(cloid, terms.clone());
            order.stage = Stage::Placed;
            order.stray = true;
            self.orders.insert(terms.key.clone(), order);
        }
        new
    }

    /// The strategy never hears of a stray order, and neither does the log.
    pub(crate) fn remove_stray(&mut self, key: &IntentKey) {
        self.strays.insert(key.clone());
        self.orders.remove(key);
    }

    /// Takes in what became of a write. `own` if the engine wanted it and not
    /// the strategy.
    pub(crate) fn settle_write(
        &mut self,
        cloid: Cloid,
        write: &Write,
        now: Timestamp,
        own: bool,
        rejection: Option<&Rejection>,
    ) {
        match write {
            Write::Place(terms) => {
                if self
                    .orders
                    .get(&terms.key)
                    .is_some_and(|order| order.stage == Stage::Sent)
                {
                    let legs = 1 + u64::from(terms.attached_stop.is_some());
                    self.pending_address_requests =
                        self.pending_address_requests.saturating_sub(legs);
                    if rejection.is_none_or(|why| why.by == RejectedBy::Venue) {
                        self.address_requests += legs;
                    }
                }
                for key in terms.order_keys() {
                    if rejection.is_some() {
                        self.orders.remove(key);
                    } else if let Some(order) = self.orders.get_mut(key) {
                        order.stage = Stage::Placed;
                    }
                }
            }
            Write::Modify { to, .. } => {
                if let Some(order) = self.orders.get_mut(&to.key) {
                    order.change.take_if(|change| change.write == cloid);
                    if rejection.is_none() && !order.is_over() {
                        order.terms = to.clone();
                    }
                }
            }
            Write::Cancel { key, .. } => {
                if rejection.is_some()
                    && let Some(order) = self.orders.get_mut(key)
                {
                    order.recovery_cancel = false;
                }
                if own && let Some(order) = self.orders.get_mut(key) {
                    order.withdrawing = false;
                    // If it worked, the end of the order is about to be reported.
                    // If it got lost, there has to be another one right away.
                    let wait = rejection.is_none_or(|why| why.by == RejectedBy::Venue);
                    order.retry_at = if wait { now + RETRY_MS } else { 0 };
                }
            }
            Write::SetLeverage { market, leverage } => {
                if let Some(market) = self.markets.get_mut(market) {
                    market.pending_leverage = None;
                    if rejection.is_none() {
                        market.leverage = Some(*leverage);
                    }
                }
            }
        }
    }

    /// Picks the orders the engine has to cancel by itself: strays, and if
    /// `opening` is set, those that would open something. Ending withdraws
    /// every resting order except a protective stop. Each comes with the
    /// number of the attempt.
    pub(crate) fn withdraw_orders(&mut self, now: Timestamp, opening: bool) -> Vec<(Write, u32)> {
        self.orders
            .iter_mut()
            .filter(|(_, order)| {
                matches!(order.stage, Stage::Placed | Stage::Triggered)
                    && rests(&order.terms)
                    && !order.is_over()
                    && (order.stray
                        || opening && !order.terms.reduce_only
                        || self.ending.is_some() && !order.protects())
                    && !order.withdrawing
                    && order.retry_at <= now
            })
            .map(|(key, order)| {
                order.withdrawing = true;
                order.withdrawals += 1;
                let cancel = Write::Cancel {
                    order: order.cloid,
                    key: key.clone(),
                    market: order.terms.market.clone(),
                };
                (cancel, order.withdrawals)
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use keeper_events::{LimitOrder, Liquidity, MarketClass, MarketInfo, StartCause};

    use super::*;

    fn number(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    fn key() -> IntentKey {
        "order".parse().unwrap()
    }

    #[test]
    fn a_position_keeps_its_average_cost() {
        use Side::{Buy, Sell};
        let mut holding = Holding::default();
        // Side, size and price; then profit, position and cost.
        for (side, size, price, profit, position, cost) in [
            (Buy, "2", "100", "0", "2", "200"),
            (Buy, "2", "110", "0", "4", "420"),
            (Sell, "1", "120", "15", "3", "315"),
            // From long to short in one trade.
            (Sell, "5", "90", "-45", "-2", "180"),
            (Buy, "1", "80", "10", "-1", "90"),
            (Buy, "1", "95", "-5", "0", "0"),
        ] {
            let realized = holding.trade(side, number(size), number(price));
            assert_eq!(realized, number(profit), "{side:?} {size} at {price}");
            assert_eq!(holding.size, number(position));
            assert_eq!(holding.cost, number(cost));
        }
        assert_eq!(holding.entry_price(), None);
    }

    /// A ledger with a buy order for 1 at 100 that is on the book.
    fn ledger() -> Ledger {
        let mut ledger = Ledger::new(number("1000"));
        ledger.start(
            1,
            0,
            &Start {
                cause: StartCause::Deployed,
                markets: vec![MarketInfo {
                    market: "BTC".into(),
                    class: MarketClass::Perp,
                    size_decimals: 5,
                    max_leverage: Some(40),
                    mark_price: None,
                }],
                positions: vec![],
            },
        );
        let write = Write::Place(PlaceOrder {
            key: key(),
            market: "BTC".into(),
            side: Side::Buy,
            size: Decimal::ONE,
            kind: OrderKind::Limit(LimitOrder {
                price: Decimal::ONE_HUNDRED,
                time_in_force: TimeInForce::Gtc,
            }),
            reduce_only: false,
            attached_stop: None,
        });
        let cloid = keeper_hyperliquid::HexBytes([0; 16]);
        ledger.add_write(cloid, None, &write, false);
        ledger.settle_write(cloid, &write, 0, false, None);
        ledger
    }

    fn hear(ledger: &mut Ledger, time: Timestamp, payload: EventPayload) {
        ledger.apply(&Event {
            seq: ledger.cursor + 1,
            time,
            payload,
        });
    }

    fn update(status: OrderStatus, remaining: &str, time: Timestamp) -> EventPayload {
        EventPayload::OrderUpdate(OrderUpdate {
            order: key(),
            market: "BTC".into(),
            status,
            remaining_size: number(remaining),
            detail: String::new(),
            time,
        })
    }

    fn fill(size: &str, time: Timestamp) -> EventPayload {
        EventPayload::Fill(Fill {
            order: key(),
            market: "BTC".into(),
            side: Side::Buy,
            price: Decimal::ONE_HUNDRED,
            size: number(size),
            fee: Decimal::ZERO,
            fee_token: "USDC".into(),
            closed_pnl: Decimal::ZERO,
            liquidity: Liquidity::Maker,
            trade_id: time,
            time,
        })
    }

    /// Whatever the order in which it hears of them, the ledger never thinks that
    /// less than 100 USDC are in use.
    #[test]
    fn fills_and_updates_may_come_in_any_order() {
        use OrderStatus::{Filled, Open};
        let reports = [
            update(Open, "0.6", 10),
            fill("0.4", 10),
            fill("0.6", 20),
            update(Filled, "0", 20),
        ];
        for order in [
            [0, 1, 2, 3],
            [1, 0, 2, 3],
            [1, 2, 0, 3],
            [0, 2, 1, 3],
            [0, 1, 3, 2],
            [0, 3, 1, 2],
            [2, 1, 0, 3],
            [3, 2, 1, 0],
        ] {
            let mut ledger = ledger();
            for index in order {
                hear(&mut ledger, 30, reports[index].clone());
                let margin = ledger.worst_margin().unwrap();
                assert!(margin >= Decimal::ONE_HUNDRED, "{order:?}: {margin}");
            }
            assert_eq!(ledger.markets["BTC"].holding.size, Decimal::ONE);
            assert_eq!(ledger.open_orders().count(), 0, "{order:?}");
        }
    }

    #[test]
    fn missing_fills_remain_reserved_after_a_long_disconnect() {
        let mut ledger = ledger();
        hear(&mut ledger, 1000, update(OrderStatus::Filled, "0", 1000));
        assert_eq!(ledger.open_orders().count(), 0);
        assert_eq!(ledger.worst_margin(), Some(Decimal::ONE_HUNDRED));
        let quiet = |time| {
            EventPayload::Funding(keeper_events::Funding {
                market: "BTC".into(),
                amount: Decimal::ZERO,
                position_size: Decimal::ZERO,
                rate: Decimal::ZERO,
                time,
            })
        };
        hear(&mut ledger, 120_000, quiet(1));
        assert_eq!(ledger.worst_margin(), Some(Decimal::ONE_HUNDRED));
    }

    #[test]
    fn an_old_price_changes_nothing() {
        let mut ledger = ledger();
        ledger.set_price("BTC", number("100"), 5);
        ledger.set_price("BTC", number("1"), 4);
        assert_eq!(ledger.markets["BTC"].price, Some(number("100")));
    }

    /// The position that Hyperliquid reports has the fill already.
    #[test]
    fn a_fill_from_before_the_reported_position_is_not_added_to_it() {
        let mut ledger = ledger();
        let start = Start {
            cause: StartCause::Resumed,
            markets: vec![MarketInfo {
                market: "BTC".into(),
                class: MarketClass::Perp,
                size_decimals: 5,
                max_leverage: Some(40),
                mark_price: None,
            }],
            positions: vec![keeper_events::Position {
                market: "BTC".into(),
                size: number("0.4"),
                entry_price: Decimal::ONE_HUNDRED,
            }],
        };
        hear(&mut ledger, 50, EventPayload::Start(start));
        hear(&mut ledger, 60, fill("0.4", 40));
        assert_eq!(ledger.markets["BTC"].holding.size, number("0.4"));
        assert_eq!(ledger.fills, 1);
        hear(&mut ledger, 70, fill("0.6", 65));
        assert_eq!(ledger.markets["BTC"].holding.size, Decimal::ONE);
    }

    #[test]
    fn a_pause_is_not_ended_by_a_start_from_before_it() {
        let mut ledger = ledger();
        assert!(ledger.add_pause(5, 0, PauseReason::StrategyFailed, String::new()));
        assert!(
            !ledger.add_pause(5, 0, PauseReason::StrategyFailed, String::new()),
            "nothing new"
        );
        let start = Start {
            cause: StartCause::Resumed,
            markets: vec![],
            positions: vec![],
        };
        ledger.start(5, 0, &start);
        assert!(ledger.pause.is_some());
        ledger.start(6, 0, &start);
        assert!(ledger.pause.is_none());
    }

    #[test]
    fn a_stored_ledger_is_the_same_when_it_is_read() {
        let mut ledger = ledger();
        ledger.set_price("BTC", number("99.5"), 5);
        ledger.add_pause(5, 0, PauseReason::Requested, "x".into());
        let json = serde_json::to_string(&ledger).unwrap();
        assert_eq!(serde_json::from_str::<Ledger>(&json).unwrap(), ledger);
    }
}
