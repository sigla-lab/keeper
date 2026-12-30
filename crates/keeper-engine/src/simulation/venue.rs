//! A made-up exchange that fills orders from candles.

use std::collections::{BTreeMap, VecDeque};

use keeper_events::{
    Candle, Decimal, EventPayload, Fill, Liquidity, MarketClass, MarketInfo, OrderKind,
    OrderStatus, OrderUpdate, PlaceOrder, Side, TimeInForce, Timestamp,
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
    limit: Decimal,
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
/// Orders fill as a whole. The book has no depth, and an order that trades at
/// once does so at the close of the latest candle, without a spread. Margin,
/// liquidations and funding are left out, and trigger orders are refused.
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
        }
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
        let answer = match self.carry_out(request.id, &request.write, now) {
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

    /// Lets the market move through a candle.
    pub fn candle(&mut self, candle: &Candle) {
        let Some(market) = self.markets.get_mut(&candle.market) else {
            return;
        };
        market.price = Some(candle.close);

        let book = std::mem::take(&mut self.book);
        for order in book {
            let (low, high) = if order.since <= candle.open_time {
                (candle.low, candle.high)
            } else {
                (candle.close, candle.close)
            };
            let fills = order.terms.market == candle.market
                && match order.terms.side {
                    Side::Buy => low < order.limit,
                    Side::Sell => high > order.limit,
                };
            if fills {
                self.fill(
                    order.id,
                    &order.terms,
                    order.limit,
                    Liquidity::Maker,
                    candle.close_time,
                );
            } else {
                self.book.push(order);
            }
        }
    }

    fn carry_out(
        &mut self,
        id: Cloid,
        write: &Write,
        now: Timestamp,
    ) -> Result<(), (&'static str, &'static str)> {
        const MISSING: (&str, &str) = (
            "missing-order",
            "Order was never placed, already canceled, or filled.",
        );
        match write {
            Write::Place(order) => {
                self.arrived.push((id, order.clone()));
                self.place(id, order, now)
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
                    limit,
                    since: now,
                };
                self.report_status(*order, to, OrderStatus::Open, to.size, "open", now);
                Ok(())
            }
            Write::Cancel { order, .. } => {
                let index = self.find(*order).ok_or(MISSING)?;
                let Resting { terms, .. } = self.book.remove(index);
                let left = terms.size;
                self.report_status(*order, &terms, OrderStatus::Canceled, left, "canceled", now);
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

    fn place(
        &mut self,
        id: Cloid,
        order: &PlaceOrder,
        now: Timestamp,
    ) -> Result<(), (&'static str, &'static str)> {
        let limit = self.check(order)?;
        let OrderKind::Limit(kind) = &order.kind else {
            unreachable!("checked above")
        };
        match (self.crosses(order, limit), kind.time_in_force) {
            (Some(_), TimeInForce::Alo) => Err((
                "bad-alo-px",
                "Post only order would have immediately matched.",
            )),
            (Some(price), _) => {
                self.fill(id, order, price, Liquidity::Taker, now);
                Ok(())
            }
            (None, TimeInForce::Ioc) => Err((
                "ioc-cancel",
                "Order could not immediately match against any resting orders.",
            )),
            (None, _) => {
                self.book.push(Resting {
                    id,
                    terms: order.clone(),
                    limit,
                    since: now,
                });
                self.report_status(id, order, OrderStatus::Open, order.size, "open", now);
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
        if order.attached_stop.is_some() {
            return Err((
                "not-simulated",
                "The simulated exchange has no attached stops.",
            ));
        }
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
        if !is_on_tick(limit.price, info) {
            return Err(("tick", "Price must be divisible by tick size."));
        }
        if order.reduce_only {
            let shrinks = match order.side {
                Side::Buy => market.holding.size < Decimal::ZERO,
                Side::Sell => market.holding.size > Decimal::ZERO,
            };
            if !shrinks {
                return Err(("reduce-only", "Reduce only order would increase position."));
            }
        } else if order.size * limit.price < MIN_VALUE {
            return Err(("min-trade-ntl", "Order must have minimum value of $10."));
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
        liquidity: Liquidity,
        time: Timestamp,
    ) {
        let Some(market) = self.markets.get_mut(&order.market) else {
            return;
        };
        let size = if order.reduce_only {
            let shrinks = match order.side {
                Side::Buy => -market.holding.size,
                Side::Sell => market.holding.size,
            };
            order.size.min(shrinks.max(Decimal::ZERO))
        } else {
            order.size
        };
        let left = order.size - size;
        // The end of the order comes before its fill. Hyperliquid promises no
        // order either, and this one is easier to get wrong.
        let (status, detail) = if left.is_zero() {
            (OrderStatus::Filled, "filled")
        } else {
            (OrderStatus::Canceled, "reduceOnlyCanceled")
        };
        if size.is_zero() {
            self.report_status(id, order, status, left, detail, time);
            return;
        }
        let closed_pnl = market.holding.trade(order.side, size, price);
        let rate = match liquidity {
            Liquidity::Taker => self.fees.taker,
            Liquidity::Maker => self.fees.maker,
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
fn is_on_tick(price: Decimal, info: &MarketInfo) -> bool {
    let price = price.normalize();
    let max_decimals: u32 = match info.class {
        MarketClass::Perp => 6,
        MarketClass::Spot => 8,
    };
    let figures = price.mantissa().unsigned_abs().to_string().len();
    price.scale() == 0
        || (figures <= 5 && price.scale() <= max_decimals.saturating_sub(info.size_decimals))
}
