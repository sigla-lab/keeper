//! A made-up exchange that fills orders from candles.

use std::collections::{BTreeMap, VecDeque};

use keeper_events::{
    Candle, Decimal, EventPayload, Fill, Funding, Liquidation, Liquidity, MarketClass, MarketInfo,
    OrderKind, OrderStatus, OrderUpdate, PlaceOrder, Side, TimeInForce, Timestamp,
    TriggerDirection,
};
use keeper_hyperliquid::Cloid;

use super::margin::Tier;
use crate::engine::{Answer, Request};
use crate::ledger::{Holding, Write};

/// The smallest order, in USDC.
/// <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/error-responses>
const MIN_VALUE: Decimal = Decimal::TEN;
const INSUFFICIENT: (&str, &str) = ("perpMarginRejected", "Insufficient margin to place order.");

/// What goes wrong with a request. The sender cannot tell the two apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fault {
    /// It times out and never arrives.
    RequestLost,
    /// It is carried out, but the answer gets lost.
    AnswerLost,
}

/// Fees as a fraction of the value that is traded.
#[derive(Clone, Copy, Debug)]
pub struct Fees {
    pub taker: Decimal,
    pub maker: Decimal,
}

impl Default for Fees {
    /// Perpetuals, lowest volume, without a builder fee.
    /// <https://hyperliquid.gitbook.io/hyperliquid-docs/trading/fees>
    fn default() -> Self {
        Self {
            taker: Decimal::new(45, 5),
            maker: Decimal::new(15, 5),
        }
    }
}

/// What the exchange reports apart from its answers. A liquidation uses the
/// last fill's order id solely to route the settlement to its deployment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub order: Cloid,
    pub payload: EventPayload,
}

struct Market {
    info: MarketInfo,
    /// The latest trade price, with the initial mark as a fallback.
    price: Option<Decimal>,
    mark: Option<Decimal>,
    holding: Holding,
    leverage: u32,
    collateral: Decimal,
    payments: BTreeMap<Timestamp, Funding>,
    tiers: Vec<Tier>,
    last_fill: Option<Cloid>,
    filled_at: Timestamp,
}

impl Market {
    fn initial_margin(&self) -> Decimal {
        self.holding.cost / Decimal::from(self.leverage)
    }

    fn equity(&self, price: Decimal) -> Decimal {
        self.collateral + self.holding.unrealized(price)
    }

    fn trade(
        &mut self,
        side: Side,
        size: Decimal,
        price: Decimal,
        fee: Decimal,
        cash: &mut Option<Decimal>,
    ) -> Decimal {
        let previous = self.holding.size;
        let initial = self.initial_margin();
        let gross = self.holding.trade(side, size, price);
        let current = self.holding.size;
        let before = self.collateral;
        let change = if current.is_zero() {
            -before
        } else if previous * current < Decimal::ZERO {
            // A flip releases the previous collateral before opening again.
            self.initial_margin() - fee - before
        } else {
            self.initial_margin() - initial - fee
        };
        self.collateral += change;
        if let Some(cash) = cash {
            *cash += gross - fee - change;
        }
        gross
    }
}

/// An order on the book.
struct Resting {
    id: Cloid,
    /// With the size that is left.
    terms: PlaceOrder,
    /// Dormant until this parent fills.
    waiting_for: Option<Cloid>,
    /// When it got this price.
    since: Timestamp,
}

/// An exchange with one account.
///
/// It leans towards the pessimistic side:
///
/// - A limit order fills only when the price goes *through* its limit. A price
///   that just touches it is not enough, because others may have been first.
/// - It fills at its limit, however far the price went.
/// - Of the candle in which an order was placed, only the close counts. The high
///   and the low may have been before the order.
///
/// - A market stop fires on equality too. A quote supplies the mark and the
///   execution price. With only one-minute candles, use the adverse extreme
///   as both: the low for a sell, the high for a buy. Orders are checked in
///   book order. A stop armed inside the candle can only see its close.
///
/// The book has unlimited depth unless explicitly bounded. A limit that trades
/// at once does so at the latest close without a spread. The initial mark
/// supplies that price before the first candle. A funded venue reserves isolated
/// margin and settles backstop liquidations. See `tests/data/isolated.md`.
pub struct SimulatedVenue {
    markets: BTreeMap<String, Market>,
    /// Oldest first.
    book: Vec<Resting>,
    /// The answer to every request that arrived, also if it was lost.
    answers: BTreeMap<Cloid, Answer>,
    /// Every request that was sent, also if it was lost on its way.
    sent: Vec<Cloid>,
    /// Every order that arrived, in order.
    arrived: Vec<(Cloid, PlaceOrder)>,
    reports: Vec<Report>,
    /// How many of the reports were taken.
    taken: usize,
    faults: VecDeque<Option<Fault>>,
    fees: Fees,
    exact_fees: bool,
    /// Cash outside isolated positions, including reservations.
    cash: Option<Decimal>,
    trades: u64,
    next_depth: Option<Decimal>,
}

impl SimulatedVenue {
    #[must_use]
    pub fn new(markets: Vec<MarketInfo>, fees: Fees) -> Self {
        Self {
            markets: markets
                .into_iter()
                .map(|info| {
                    let market = Market {
                        price: info.mark_price,
                        mark: info.mark_price,
                        tiers: info
                            .max_leverage
                            .filter(|max| *max > 0)
                            .map_or_else(Vec::new, |max| vec![Tier::single(max)]),
                        last_fill: None,
                        filled_at: 0,
                        info,
                        leverage: 1,
                        collateral: Decimal::ZERO,
                        payments: BTreeMap::new(),
                        holding: Holding::default(),
                    };
                    (market.info.market.clone(), market)
                })
                .collect(),
            book: Vec::new(),
            answers: BTreeMap::new(),
            sent: Vec::new(),
            arrived: Vec::new(),
            reports: Vec::new(),
            taken: 0,
            faults: VecDeque::new(),
            fees,
            exact_fees: false,
            cash: None,
            trades: 0,
            next_depth: None,
        }
    }

    pub(super) fn fund(&mut self, balance: Decimal) {
        self.cash.get_or_insert(balance);
    }

    /// Settles a historical hourly rate on the signed position at the oracle price.
    /// <https://hyperliquid.gitbook.io/hyperliquid-docs/trading/funding>
    pub fn funding(
        &mut self,
        market: &str,
        time: Timestamp,
        oracle_price: Decimal,
        rate: Decimal,
    ) -> Option<Funding> {
        let position_size = self.position(market);
        if position_size.is_zero() {
            return None;
        }
        let payment = Funding {
            market: market.into(),
            position_size,
            amount: -position_size * oracle_price * rate,
            rate,
            time,
        };
        Some(self.settle(payment))
    }

    pub(super) fn settle(&mut self, payment: Funding) -> Funding {
        let Some(market) = self.markets.get_mut(&payment.market) else {
            return payment;
        };
        if let Some(previous) = market.payments.get(&payment.time) {
            return previous.clone();
        }
        market.payments.insert(payment.time, payment.clone());
        if market.holding.size.is_zero() {
            // A settled payment can arrive after the position has closed.
            if let Some(cash) = &mut self.cash {
                *cash += payment.amount;
            }
            return payment;
        }
        market.collateral += payment.amount;
        if let Some(price) = market.mark
            && self.breached(&payment.market, price)
        {
            self.liquidate(&payment.market, price, payment.time);
        }
        payment
    }

    /// Retains the full fee for historical backtests. Ordinary simulations
    /// report fees to the nearest millionth of a USDC.
    #[must_use]
    pub fn with_exact_fees(mut self) -> Self {
        self.exact_fees = true;
        self
    }

    /// Sets the starting USDC balance for a standalone simulation.
    /// A simulation with an engine defaults to the combined allocations.
    #[must_use]
    pub fn with_isolated_margin(mut self, balance: Decimal) -> Self {
        self.cash = Some(balance);
        self
    }

    /// Supplies the market's ascending (lower notional, maximum leverage) table.
    /// Without one, the market's maximum leverage applies to every notional.
    pub fn set_margin_tiers(
        &mut self,
        market: &str,
        entries: &[(Decimal, u32)],
    ) -> Result<(), &'static str> {
        let market = self.markets.get_mut(market).ok_or("unknown market")?;
        let max = market.info.max_leverage.ok_or("market has no leverage")?;
        market.tiers = Tier::table(entries, max).ok_or("invalid margin tiers")?;
        Ok(())
    }

    #[must_use]
    pub fn maintenance_margin(&self, market: &str, price: Decimal) -> Option<Decimal> {
        let market = self.markets.get(market)?;
        Tier::maintenance(&market.tiers, market.holding.size.abs() * price)
    }

    #[must_use]
    pub fn liquidation_price(&self, name: &str) -> Option<Decimal> {
        let market = self.markets.get(name)?;
        let price = Tier::liquidation_price(&market.tiers, &market.holding, market.collateral)?;
        // A recurring rate can put the inverse just off an exact tick. Only
        // snap to that tick when the forward calculation confirms equality.
        let unit = price_tick(price, &market.info);
        let nearest = (price / unit).round() * unit;
        if self.maintenance_margin(name, nearest) == Some(market.equity(nearest)) {
            return Some(nearest);
        }
        Some(price)
    }

    /// The collateral at entry prices, after fees and funding.
    #[must_use]
    pub fn isolated_margin(&self, market: &str) -> Option<Decimal> {
        self.markets.get(market).map(|market| market.collateral)
    }

    /// Cash still available for opening orders. The book itself owns the
    /// reservations, so cancellations and partial fills release them once.
    #[must_use]
    pub fn available(&self) -> Option<Decimal> {
        self.cash.map(|cash| {
            cash - self
                .book
                .iter()
                .map(|order| self.reserved(&order.terms))
                .sum::<Decimal>()
        })
    }

    fn reserved(&self, order: &PlaceOrder) -> Decimal {
        match &order.kind {
            OrderKind::Limit(limit) if !order.reduce_only => {
                order.size * limit.price / Decimal::from(self.markets[&order.market].leverage)
            }
            _ => Decimal::ZERO,
        }
    }

    fn check_margin(
        &self,
        order: &PlaceOrder,
        replaced: Option<&PlaceOrder>,
    ) -> Result<(), (&'static str, &'static str)> {
        if let Some(available) = self.available() {
            let mut needed = self.reserved(order);
            if !order.reduce_only
                && let OrderKind::Limit(limit) = &order.kind
                && let Some(price) = self.crosses(order, limit.price)
            {
                // A short that crosses can cost more than its limit.
                let leverage = self.markets[&order.market].leverage;
                needed = needed.max(order.size * price / Decimal::from(leverage));
            }
            if needed > available + replaced.map_or(Decimal::ZERO, |old| self.reserved(old)) {
                return Err(INSUFFICIENT);
            }
        }
        Ok(())
    }

    /// Bounds the next fill, for a replay with known available liquidity.
    /// Ordinary candle replays have unlimited depth.
    pub fn limit_next_fill_to(&mut self, size: Decimal) {
        assert!(size > Decimal::ZERO);
        self.next_depth = Some(size);
    }

    /// Says what goes wrong with the next requests, one after the other. `None`
    /// is a request that goes well, like all that come after.
    pub fn inject(&mut self, faults: impl IntoIterator<Item = Option<Fault>>) {
        self.faults.extend(faults);
    }

    /// Every order that ever arrived here, also those that were refused. The same
    /// one twice would show.
    #[must_use]
    pub fn arrived(&self) -> &[(Cloid, PlaceOrder)] {
        &self.arrived
    }

    /// The id of every request that was ever sent, also of those that got lost.
    #[must_use]
    pub fn sent(&self) -> &[Cloid] {
        &self.sent
    }

    /// The orders on the book, oldest first.
    pub fn open_orders(&self) -> impl Iterator<Item = &PlaceOrder> {
        self.book.iter().map(|order| &order.terms)
    }

    #[must_use]
    pub fn position(&self, market: &str) -> Decimal {
        self.markets
            .get(market)
            .map_or(Decimal::ZERO, |market| market.holding.size)
    }

    /// The open sizes by client order id, as seen by the exchange.
    /// Reconcile a restarted deployment against the simulated book and account.
    pub fn reconcile(
        &self,
        engine: &mut crate::Engine,
        id: &str,
        now: Timestamp,
    ) -> Result<Vec<crate::Step>, crate::Error> {
        let positions = self
            .markets
            .keys()
            .map(|name| (name.clone(), self.position(name)))
            .collect();
        let marks = self
            .markets
            .iter()
            .filter_map(|(name, market)| market.mark.map(|mark| (name.clone(), mark)))
            .collect();
        engine.reconcile(id, now, &positions, &self.open_sizes(), &marks)
    }

    pub(super) fn open_sizes(&self) -> BTreeMap<Cloid, Decimal> {
        self.book
            .iter()
            .map(|order| (order.id, order.terms.size))
            .collect()
    }

    /// Takes a request. `Unknown` means that the sender got no answer.
    pub fn send(&mut self, request: &Request, now: Timestamp) -> Answer {
        self.sent.push(request.id);
        let fault = self.faults.pop_front().flatten();
        if fault == Some(Fault::RequestLost) {
            return Answer::Unknown;
        }
        let answer = match self.carry_out(request, now) {
            Ok(()) => Answer::Accepted,
            Err((code, message)) => Answer::Rejected {
                code: code.into(),
                message: message.into(),
            },
        };
        self.answers.insert(request.id, answer.clone());
        if fault == Some(Fault::AnswerLost) {
            return Answer::Unknown;
        }
        answer
    }

    /// Looks up what became of a request. Nothing is ever still on its way here,
    /// so one that is not known never arrived.
    #[must_use]
    pub fn look_up(&self, request: Cloid) -> Answer {
        self.answers
            .get(&request)
            .cloned()
            .unwrap_or(Answer::NeverArrived)
    }

    /// The next report that was not taken yet.
    pub fn next_report(&mut self) -> Option<Report> {
        let report = self.reports.get(self.taken).cloned()?;
        self.taken += 1;
        Some(report)
    }

    /// Reports everything from the beginning again, as for a client that has just
    /// connected and asks for the history.
    pub fn reconnect(&mut self) {
        self.taken = 0;
    }

    fn breached(&self, name: &str, price: Decimal) -> bool {
        let Some(market) = self.markets.get(name) else {
            return false;
        };
        self.cash.is_some()
            && !market.holding.size.is_zero()
            && self
                .maintenance_margin(name, price)
                .is_some_and(|maintenance| market.equity(price) <= maintenance)
    }

    fn liquidate(&mut self, name: &str, price: Decimal, time: Timestamp) {
        let market = self.markets.get_mut(name).expect("checked on breach");
        let order = market.last_fill.expect("a position has a fill");
        let size = market.holding.size.abs();
        let side = if market.holding.size.is_sign_positive() {
            Side::Sell
        } else {
            Side::Buy
        };
        let price = round_exit(price, &market.info, side);
        let gross_pnl = market.holding.trade(side, size, price);
        let forfeited_margin = std::mem::take(&mut market.collateral) + gross_pnl;
        self.trades += 1;
        self.reports.push(Report {
            order,
            payload: EventPayload::Liquidation(Liquidation {
                market: name.into(),
                side,
                size,
                price,
                gross_pnl,
                forfeited_margin,
                time,
                trade_id: self.trades,
            }),
        });
        self.cancel_reductions(name, time);
    }

    fn cancel_reductions(&mut self, name: &str, time: Timestamp) {
        while let Some(index) = self.book.iter().position(|other| {
            other.terms.market == name && other.terms.reduce_only && other.waiting_for.is_none()
        }) {
            self.cancel(index, "reduceOnlyCanceled", time);
        }
    }

    /// Cancel an order directly at the exchange, as the account owner could.
    pub fn cancel_external(&mut self, id: Cloid, now: Timestamp) {
        if let Some(index) = self.find(id) {
            self.cancel(index, "canceled", now);
        }
    }

    /// What happens to a resting entry that would fill without enough margin.
    /// Hyperliquid cancels it alone. Its stop stays on the book, unlike after
    /// any other cancellation, and no report says so.
    pub fn cancel_for_margin(&mut self, id: Cloid, now: Timestamp) {
        for order in &mut self.book {
            if order.waiting_for == Some(id) {
                order.waiting_for = None;
            }
        }
        if let Some(index) = self.find(id) {
            self.cancel(index, "marginCanceled", now);
        }
    }

    /// A mark moves stops, independently of the trade prices that move limits.
    pub fn mark(&mut self, market: &str, price: Decimal, now: Timestamp) {
        let Some(state) = self.markets.get_mut(market) else {
            return;
        };
        state.mark = Some(price);
        if self.breached(market, price) {
            self.liquidate(market, price, now);
            return;
        }
        for id in self.orders_in(market) {
            if let Some(index) = self.find(id) {
                self.trigger(index, price, now);
            }
        }
    }

    fn orders_in(&self, market: &str) -> Vec<Cloid> {
        self.book
            .iter()
            .filter(|order| order.terms.market == market)
            .map(|order| order.id)
            .collect()
    }

    /// Lets the market move through a candle.
    pub fn candle(&mut self, candle: &Candle) {
        let Some(market) = self.markets.get_mut(&candle.market) else {
            return;
        };
        market.price = Some(candle.close);
        market.mark = Some(candle.close);
        if self.risk_first(candle) {
            return;
        }

        // A fill may remove siblings or activate a child. Check each surviving
        // order once, using only prices that can follow activation.
        for id in self.orders_in(&candle.market) {
            let Some(index) = self.find(id) else { continue };
            let order = &self.book[index];
            let (low, high) = if order.since <= candle.open_time {
                (candle.low, candle.high)
            } else {
                (candle.close, candle.close)
            };
            let adverse = match order.terms.side {
                Side::Buy => high,
                Side::Sell => low,
            };
            let OrderKind::Limit(limit) = &order.terms.kind else {
                self.trigger(index, adverse, candle.close_time);
                continue;
            };
            let fills = match order.terms.side {
                Side::Buy => low < limit.price,
                Side::Sell => high > limit.price,
            };
            if fills {
                let price = limit.price;
                let order = self.book.remove(index);
                self.fill(
                    order.id,
                    &order.terms,
                    price,
                    Some((index, order.since)),
                    candle.close_time,
                );
                if self.risk_at_close(candle) {
                    return;
                }
            }
        }
    }

    // A gap is settled at the open. On an intrabar crossing only a stop
    // already active and strictly ahead of liquidation can intervene.
    fn risk_first(&mut self, candle: &Candle) -> bool {
        let name = &candle.market;
        let market = &self.markets[name];
        if market.filled_at > candle.open_time {
            return self.risk_at_close(candle);
        }
        if self.breached(name, candle.open) {
            self.liquidate(name, candle.open, candle.close_time);
            return true;
        }
        let long = market.holding.size > Decimal::ZERO;
        let adverse = if long { candle.low } else { candle.high };
        self.risk_at(candle, candle.open, adverse, candle.open_time)
    }

    // The extremes may precede a fill. Only the close can test the new
    // position and its newly armed stop before another order matches.
    fn risk_at_close(&mut self, candle: &Candle) -> bool {
        self.risk_at(candle, candle.close, candle.close, candle.close_time)
    }

    fn risk_at(
        &mut self,
        candle: &Candle,
        first_price: Decimal,
        adverse: Decimal,
        active_by: Timestamp,
    ) -> bool {
        let name = &candle.market;
        let long = self.markets[name].holding.size > Decimal::ZERO;
        while self.breached(name, adverse) {
            let threshold = self.liquidation_price(name).unwrap_or(adverse);
            let earlier = self
                .book
                .iter()
                .enumerate()
                .filter_map(|(index, order)| {
                    let OrderKind::Trigger(trigger) = &order.terms.kind else {
                        return None;
                    };
                    if order.terms.market != *name
                        || order.waiting_for.is_some()
                        || order.since > active_by
                    {
                        return None;
                    }
                    let price = trigger.trigger_price;
                    // Test equity at the stop directly. Inverting a recurring
                    // tier rate can move the computed threshold off a tie.
                    (!self.breached(name, price) && !self.reducible(&order.terms).is_zero())
                        .then_some((index, price))
                })
                .max_by_key(|&(_, price)| if long { price } else { -price });
            let Some((index, price)) = earlier else {
                self.liquidate(name, threshold, candle.close_time);
                return true;
            };
            let price = if long {
                price.min(first_price)
            } else {
                price.max(first_price)
            };
            self.trigger(index, price, candle.close_time);
        }
        false
    }

    fn trigger(&mut self, index: usize, price: Decimal, now: Timestamp) {
        let order = &self.book[index];
        let OrderKind::Trigger(trigger) = &order.terms.kind else {
            return;
        };
        if order.waiting_for.is_some() {
            return;
        }
        let reached = match order.terms.side {
            Side::Buy => price >= trigger.trigger_price,
            Side::Sell => price <= trigger.trigger_price,
        };
        if !reached {
            return;
        }
        let Resting { id, mut terms, .. } = self.book.remove(index);
        let position = self.reducible(&terms);
        if terms.size.is_zero() {
            terms.size = position;
        }
        let rejection = if position.is_zero() {
            Some("reduceOnlyRejected")
        } else if terms.size < position && terms.size * price < MIN_VALUE {
            Some("minTradeNtlRejected")
        } else {
            None
        };
        if let Some(reason) = rejection {
            self.report_status(id, &terms, OrderStatus::Rejected, terms.size, reason, now);
            return;
        }
        self.report_status(
            id,
            &terms,
            OrderStatus::Triggered,
            terms.size,
            "triggered",
            now,
        );
        self.fill(id, &terms, price, None, now);
    }

    fn reducible(&self, order: &PlaceOrder) -> Decimal {
        let position = self.position(&order.market);
        match order.side {
            Side::Buy => (-position).max(Decimal::ZERO),
            Side::Sell => position.max(Decimal::ZERO),
        }
    }

    fn carry_out(
        &mut self,
        request: &Request,
        now: Timestamp,
    ) -> Result<(), (&'static str, &'static str)> {
        const MISSING: (&str, &str) = (
            "missing-order",
            "Order was never placed, already canceled, or filled.",
        );
        let id = request.id;
        match &request.write {
            Write::Place(order) => {
                self.arrived.push((id, order.clone()));
                let stop = match (order.attached_order(), request.attached_cloid) {
                    (Some(stop), Some(child)) if child != id => Some((child, stop)),
                    (None, None) => None,
                    _ => return Err(("invalid-stop", "The stop needs a separate id.")),
                };
                self.place(id, order, now)?;
                if let Some((child, stop)) = stop {
                    let parent = self.find(id).map(|_| id);
                    self.rest(child, &stop, parent, now);
                    // An immediate fill can flatten the position before the
                    // child reaches the book.
                    if parent.is_none() && self.position(&stop.market).is_zero() {
                        self.cancel(self.book.len() - 1, "reduceOnlyCanceled", now);
                    }
                }
                Ok(())
            }
            Write::Modify { order, to } => {
                let index = self.find(*order).ok_or(MISSING)?;
                let limit = self.check(to)?;
                if self.crosses(to, limit).is_some() {
                    return Err((
                        "bad-alo-px",
                        "Post only order would have immediately matched.",
                    ));
                }
                self.check_margin(to, Some(&self.book[index].terms))?;
                self.book[index] = Resting {
                    id: *order,
                    terms: to.clone(),
                    waiting_for: None,
                    since: now,
                };
                self.report_status(*order, to, OrderStatus::Open, to.size, "open", now);
                Ok(())
            }
            Write::Cancel { order, .. } => {
                let index = self.find(*order).ok_or(MISSING)?;
                self.cancel(index, "canceled", now);
                Ok(())
            }
            Write::SetLeverage { market, leverage } => self.set_leverage(market, *leverage),
        }
    }

    fn set_leverage(
        &mut self,
        name: &str,
        leverage: u32,
    ) -> Result<(), (&'static str, &'static str)> {
        let invalid = ("invalid-leverage", "Invalid leverage value");
        let market = self.markets.get(name).ok_or(invalid)?;
        if leverage == 0 || market.info.max_leverage.is_none_or(|max| leverage > max) {
            return Err(invalid);
        }
        let previous = market.initial_margin();
        let next = market.holding.cost / Decimal::from(leverage);
        let change = next - previous;
        if let Some(available) = self.available() {
            let reserved = self
                .book
                .iter()
                .filter(|order| order.terms.market == name)
                .map(|order| self.reserved(&order.terms))
                .sum::<Decimal>();
            let updated = reserved * Decimal::from(market.leverage) / Decimal::from(leverage);
            if change + updated > available + reserved {
                return Err(INSUFFICIENT);
            }
        }
        let market = self.markets.get_mut(name).expect("checked above");
        market.leverage = leverage;
        market.collateral += change;
        if let Some(cash) = &mut self.cash {
            *cash -= change;
        }
        Ok(())
    }

    fn find(&self, order: Cloid) -> Option<usize> {
        self.book.iter().position(|resting| resting.id == order)
    }

    fn rest(&mut self, id: Cloid, terms: &PlaceOrder, waiting_for: Option<Cloid>, now: Timestamp) {
        self.book.push(Resting {
            id,
            terms: terms.clone(),
            waiting_for,
            since: now,
        });
        self.report_status(id, terms, OrderStatus::Open, terms.size, "open", now);
    }

    fn cancel(&mut self, index: usize, reason: &str, now: Timestamp) {
        let Resting { id, terms, .. } = self.book.remove(index);
        self.report_status(id, &terms, OrderStatus::Canceled, terms.size, reason, now);
        if let Some(child) = self
            .book
            .iter()
            .position(|order| order.waiting_for == Some(id))
        {
            self.cancel(child, reason, now);
        }
    }

    fn place(
        &mut self,
        id: Cloid,
        order: &PlaceOrder,
        now: Timestamp,
    ) -> Result<(), (&'static str, &'static str)> {
        if let OrderKind::Trigger(trigger) = &order.kind {
            if !order.reduce_only
                || trigger.direction != TriggerDirection::StopLoss
                || trigger.limit_price.is_some()
            {
                return Err((
                    "not-simulated",
                    "Only reduce-only market stops are simulated.",
                ));
            }
            let info = &self
                .markets
                .get(&order.market)
                .ok_or(("unknown-market", "There is no such market."))?
                .info;
            if order.size.normalize().scale() > info.size_decimals {
                return Err(("lot-size", "Order has invalid size."));
            }
            check_tick(trigger.trigger_price, info)?;
            self.rest(id, order, None, now);
            return Ok(());
        }
        let limit = self.check(order)?;
        let OrderKind::Limit(kind) = &order.kind else {
            unreachable!("checked above")
        };
        self.check_margin(order, None)?;
        // The same account can't trade with itself. Cancel the maker and its
        // dormant child before considering any synthetic liquidity.
        let own = |resting: &Resting| {
            let maker = &resting.terms;
            if maker.market != order.market || maker.side == order.side {
                return false;
            }
            let OrderKind::Limit(price) = &maker.kind else {
                return false;
            };
            match order.side {
                Side::Buy => limit >= price.price,
                Side::Sell => limit <= price.price,
            }
        };
        if kind.time_in_force != TimeInForce::Alo {
            while let Some(index) = self.book.iter().position(own) {
                self.cancel(index, "selfTradeCanceled", now);
            }
        }
        match (self.crosses(order, limit), kind.time_in_force) {
            (Some(_), TimeInForce::Alo) => Err((
                "bad-alo-px",
                "Post only order would have immediately matched.",
            )),
            (Some(price), _) => {
                self.fill(id, order, price, None, now);
                Ok(())
            }
            (None, TimeInForce::Ioc) => Err((
                "ioc-cancel",
                "Order could not immediately match against any resting orders.",
            )),
            (None, _) => {
                self.rest(id, order, None, now);
                if order.reduce_only {
                    self.prune_closing_limits(&order.market, now);
                }
                Ok(())
            }
        }
    }

    /// Refuses what Hyperliquid would. Gives the limit price.
    fn check(&self, order: &PlaceOrder) -> Result<Decimal, (&'static str, &'static str)> {
        let market = self
            .markets
            .get(&order.market)
            .ok_or(("unknown-market", "There is no such market."))?;
        let OrderKind::Limit(limit) = &order.kind else {
            return Err((
                "not-simulated",
                "The simulated exchange has no trigger orders.",
            ));
        };
        let info = &market.info;
        if order.size.normalize().scale() > info.size_decimals {
            return Err(("lot-size", "Order has invalid size."));
        }
        check_tick(limit.price, info)?;
        if let Some(stop) = &order.attached_stop {
            check_tick(stop.trigger_price, info)?;
        }
        if order.reduce_only && self.reducible(order).is_zero() {
            return Err(("reduce-only", "Reduce only order would increase position."));
        }
        if order.size <= Decimal::ZERO || order.size.checked_mul(limit.price).is_none() {
            return Err(("lot-size", "Order has invalid size."));
        }
        // A full reduce-only IOC can flatten a position worth less than $10.
        let flattening = order.reduce_only
            && limit.time_in_force == TimeInForce::Ioc
            && order.size == self.reducible(order);
        if order.size * limit.price < MIN_VALUE && !flattening {
            let code = if order.reduce_only {
                "minTradeNtlRejected"
            } else {
                "min-trade-ntl"
            };
            return Err((code, "Order must have minimum value of $10."));
        }
        Ok(limit.price)
    }

    /// The price at which an order trades at once, if it does.
    fn crosses(&self, order: &PlaceOrder, limit: Decimal) -> Option<Decimal> {
        let price = self.markets.get(&order.market)?.price?;
        let through = match order.side {
            Side::Buy => price < limit,
            Side::Sell => price > limit,
        };
        through.then_some(price)
    }

    fn fill(
        &mut self,
        id: Cloid,
        order: &PlaceOrder,
        price: Decimal,
        maker: Option<(usize, Timestamp)>,
        time: Timestamp,
    ) {
        let available = if order.reduce_only {
            order.size.min(self.reducible(order))
        } else {
            order.size
        };
        let size = self
            .next_depth
            .take()
            .map_or(available, |depth| available.min(depth));
        let left = order.size - size;
        // The end of the order comes before its fill. Hyperliquid promises no
        // order either, and this one is easier to get wrong.
        let ioc = matches!(&order.kind, OrderKind::Limit(limit) if limit.time_in_force == TimeInForce::Ioc);
        let (status, detail) = if left.is_zero() || (ioc && size > Decimal::ZERO) {
            (OrderStatus::Filled, "filled")
        } else if size < available && matches!(&order.kind, OrderKind::Limit(_)) {
            (OrderStatus::Open, "open")
        } else {
            (OrderStatus::Canceled, "reduceOnlyCanceled")
        };
        if size.is_zero() {
            self.report_status(id, order, status, left, detail, time);
            return;
        }
        let market = self
            .markets
            .get_mut(&order.market)
            .expect("checked on placement");
        let (liquidity, rate) = if maker.is_some() {
            (Liquidity::Maker, self.fees.maker)
        } else {
            (Liquidity::Taker, self.fees.taker)
        };
        let fee = size * price * rate;
        let fee = if self.exact_fees {
            fee
        } else {
            fee.round_dp(6)
        };
        market.last_fill = Some(id);
        market.filled_at = time;
        let closed_pnl = market.trade(order.side, size, price, fee, &mut self.cash);
        self.trades += 1;
        let fill = Fill {
            order: order.key.clone(),
            market: order.market.clone(),
            side: order.side,
            price,
            size,
            fee,
            fee_token: "USDC".into(),
            closed_pnl,
            liquidity,
            trade_id: self.trades,
            time,
        };
        self.report_status(id, order, status, left, detail, time);
        self.reports.push(Report {
            order: id,
            payload: EventPayload::Fill(fill),
        });
        if status == OrderStatus::Open {
            let mut remaining = order.clone();
            remaining.size = left;
            // Only a new taker remainder goes to the back of the book.
            let (index, since) = maker.unwrap_or((self.book.len(), time));
            self.book.insert(
                index,
                Resting {
                    id,
                    terms: remaining,
                    waiting_for: None,
                    since,
                },
            );
        } else if let Some(child) = self
            .book
            .iter_mut()
            .find(|child| child.waiting_for == Some(id))
        {
            child.waiting_for = None;
            child.since = time;
        }
        if self.position(&order.market).is_zero() {
            self.cancel_reductions(&order.market, time);
        } else {
            self.prune_closing_limits(&order.market, time);
        }
    }

    // Grid FINDINGS §3: an older limit is displaced only when newer
    // reduce-only limits already cover the whole position.
    fn prune_closing_limits(&mut self, market: &str, now: Timestamp) {
        let position = self.position(market).abs();
        let mut newer = Decimal::ZERO;
        for index in (0..self.book.len()).rev() {
            let order = &self.book[index].terms;
            if order.market == market
                && order.reduce_only
                && matches!(order.kind, OrderKind::Limit(_))
            {
                if newer >= position {
                    self.cancel(index, "reduceOnlyCanceled", now);
                } else {
                    newer += order.size;
                }
            }
        }
    }

    fn report_status(
        &mut self,
        id: Cloid,
        order: &PlaceOrder,
        status: OrderStatus,
        remaining_size: Decimal,
        detail: &str,
        time: Timestamp,
    ) {
        self.reports.push(Report {
            order: id,
            payload: EventPayload::OrderUpdate(OrderUpdate {
                order: order.key.clone(),
                market: order.market.clone(),
                status,
                remaining_size,
                detail: detail.into(),
                time,
            }),
        });
    }
}

/// <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/tick-and-lot-size>
fn price_tick(price: Decimal, info: &MarketInfo) -> Decimal {
    let mut places = 6_u32.saturating_sub(info.size_decimals);
    let mut unit = Decimal::new(1, places);
    while places > 0 && price >= unit * Decimal::from(100_000) {
        unit *= Decimal::TEN;
        places -= 1;
    }
    unit
}

fn round_exit(price: Decimal, info: &MarketInfo, side: Side) -> Decimal {
    let unit = price_tick(price, info);
    let units = price / unit;
    let rounded = match side {
        Side::Buy => units.ceil(),
        Side::Sell => units.floor(),
    };
    (rounded * unit).normalize()
}

/// <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/tick-and-lot-size>
fn check_tick(price: Decimal, info: &MarketInfo) -> Result<(), (&'static str, &'static str)> {
    let price = price.normalize();
    if price <= Decimal::ZERO {
        return Err(("tick", "Price must be divisible by tick size."));
    }
    let max_decimals: u32 = match info.class {
        MarketClass::Perp => 6,
        MarketClass::Spot => 8,
    };
    let figures = price.mantissa().unsigned_abs().to_string().len();
    if price.scale() == 0
        || (figures <= 5 && price.scale() <= max_decimals.saturating_sub(info.size_decimals))
    {
        Ok(())
    } else {
        Err(("tick", "Price must be divisible by tick size."))
    }
}
