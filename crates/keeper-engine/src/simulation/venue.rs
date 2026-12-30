//! A made-up exchange that fills orders from candles.

use std::collections::{BTreeMap, VecDeque};

use keeper_events::{
    Candle, Decimal, EventPayload, Fill, Liquidity, MarketClass, MarketInfo, OrderKind,
    OrderStatus, OrderUpdate, PlaceOrder, Side, TimeInForce, Timestamp, TriggerDirection,
};
use keeper_hyperliquid::Cloid;

use crate::engine::{Answer, Request};
use crate::ledger::{Holding, Write};

/// The smallest order, in USDC.
/// <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/error-responses>
const MIN_VALUE: Decimal = Decimal::TEN;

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

/// What the exchange reports about an order, apart from its answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub order: Cloid,
    pub payload: EventPayload,
}

struct Market {
    info: MarketInfo,
    /// The close of the latest candle.
    price: Option<Decimal>,
    holding: Holding,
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
/// at once does so at the latest close without a spread. Margin, liquidations
/// and funding are left out.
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
                        info,
                        price: None,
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
            trades: 0,
            next_depth: None,
        }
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

    /// A mark moves stops, independently of the trade prices that move limits.
    pub fn mark(&mut self, market: &str, price: Decimal, now: Timestamp) {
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
            }
        }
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
            Write::SetLeverage { market, leverage } => {
                let max = self
                    .markets
                    .get(market)
                    .and_then(|market| market.info.max_leverage);
                if max.is_some_and(|max| *leverage <= max) {
                    Ok(())
                } else {
                    Err(("invalid-leverage", "Invalid leverage value"))
                }
            }
        }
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
        if order.size * limit.price < MIN_VALUE {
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
        let closed_pnl = market.holding.trade(order.side, size, price);
        let (liquidity, rate) = if maker.is_some() {
            (Liquidity::Maker, self.fees.maker)
        } else {
            (Liquidity::Taker, self.fees.taker)
        };
        self.trades += 1;
        let fill = Fill {
            order: order.key.clone(),
            market: order.market.clone(),
            side: order.side,
            price,
            size,
            fee: (size * price * rate).round_dp(6),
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
            while let Some(index) = self.book.iter().position(|other| {
                other.terms.market == order.market
                    && other.terms.reduce_only
                    && other.waiting_for.is_none()
            }) {
                self.cancel(index, "reduceOnlyCanceled", time);
            }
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
fn check_tick(price: Decimal, info: &MarketInfo) -> Result<(), (&'static str, &'static str)> {
    let price = price.normalize();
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
