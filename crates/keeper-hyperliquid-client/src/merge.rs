//! Puts together what arrives twice, late or in pieces: live messages, the
//! snapshot after subscribing, and what was read to close a gap. Everything here
//! is plain state without a connection or a clock.
use crate::{
    client::PAGE,
    event::{Fill, OrderUpdate},
};
use keeper_events::{Candle, OrderStatus, Timestamp};
use std::collections::{BTreeSet, HashMap};

/// How far back to look again after a gap, in milliseconds. Covers messages that
/// did not arrive in the order of their time.
const OVERLAP: Timestamp = 60_000;

/// See <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/info-endpoint#retrieve-a-users-fills-by-time>.
const FILLS_KEPT: usize = 10_000;

/// The documentation says that this together identifies a trade:
/// <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/websocket/subscriptions#data-type-definitions>.
type TradeKey = (Timestamp, String, u64);

fn trade_key(fill: &Fill) -> TradeKey {
    (fill.time, fill.market.clone(), fill.trade_id)
}

/// The fills that were delivered.
pub(crate) struct Fills {
    /// Nothing older is delivered any more.
    since: Timestamp,
    seen: BTreeSet<TradeKey>,
}

impl Fills {
    pub fn new(since: Timestamp) -> Self {
        Self {
            since,
            seen: BTreeSet::new(),
        }
    }

    /// Where to start reading after a gap.
    pub fn since(&self) -> Timestamp {
        self.since
    }

    /// Whether `history`, read from [`Self::since`] and oldest first, starts too
    /// late to be complete. Hyperliquid keeps only the latest fills of an account.
    pub fn is_cut_off(&self, history: &[Fill]) -> bool {
        match (self.seen.last(), history.first()) {
            (Some((newest, ..)), Some(oldest)) => oldest.time > *newest,
            _ => history.len() >= FILLS_KEPT,
        }
    }

    /// Returns those that were not delivered yet, oldest first.
    pub fn add(&mut self, mut fills: Vec<Fill>) -> Vec<Fill> {
        fills.sort_by_key(|fill| fill.time);
        fills.retain(|fill| fill.time >= self.since && self.seen.insert(trade_key(fill)));
        if let Some((newest, ..)) = self.seen.last() {
            self.since = self.since.max(newest.saturating_sub(OVERLAP));
            self.seen = self.seen.split_off(&(self.since, String::new(), 0));
        }
        fills
    }
}

/// The latest status of every order that is not finished, and of those that
/// finished lately.
pub(crate) struct Orders {
    since: Timestamp,
    newest: Timestamp,
    /// What was delivered for an order at the latest time it changed. An order can
    /// change more than once in a millisecond.
    known: HashMap<u64, Vec<OrderUpdate>>,
}

impl Orders {
    pub fn new(since: Timestamp) -> Self {
        Self {
            since,
            newest: since,
            known: HashMap::new(),
        }
    }

    /// Whether `history`, oldest first, starts too late to be complete.
    pub fn is_cut_off(&self, history: &[OrderUpdate]) -> bool {
        history.len() >= PAGE
            && history
                .first()
                .is_some_and(|oldest| oldest.time > self.since)
    }

    /// Returns those that are news. When an order is canceled, Hyperliquid reports
    /// the stop attached to it first, in the same millisecond. That would look as if
    /// only the stop was gone, so the older order goes first.
    pub fn add_all(&mut self, mut updates: Vec<OrderUpdate>) -> Vec<OrderUpdate> {
        updates.sort_by_key(|update| (update.time, update.order_id));
        updates
            .into_iter()
            .filter_map(|update| self.add(update))
            .collect()
    }

    /// Returns `update` if it is news. What is older than the last one delivered
    /// for the same order is not, and a finished order stays finished.
    pub fn add(&mut self, update: OrderUpdate) -> Option<OrderUpdate> {
        let known = self.known.entry(update.order_id).or_default();
        let is_news = match known.last() {
            Some(last) => {
                !is_finished(last) && update.time >= last.time && !known.contains(&update)
            }
            None => update.time >= self.since,
        };
        if !is_news {
            if known.is_empty() {
                self.known.remove(&update.order_id);
            }
            return None;
        }
        known.retain(|earlier| earlier.time == update.time);
        known.push(update.clone());
        if update.time > self.newest {
            self.newest = update.time;
            self.since = self.since.max(self.newest.saturating_sub(OVERLAP));
            self.known.retain(|_, updates| {
                let keep = |last: &OrderUpdate| !is_finished(last) || last.time >= self.since;
                updates.last().is_some_and(keep)
            });
        }
        Some(update)
    }
}

fn is_finished(order: &OrderUpdate) -> bool {
    order.status.is_some_and(OrderStatus::is_final)
}

/// Finds out when a candle is over.
///
/// Hyperliquid does not say so. It sends the candle again after every trade, and
/// nothing at all for a candle without trades. So a candle is over once a later
/// one has arrived.
pub(crate) struct Candles {
    /// The open time of the last one delivered.
    delivered: Option<Timestamp>,
    /// That candle itself, as read from the history after a restart.
    last: Option<Candle>,
    current: Option<Candle>,
}

impl Candles {
    pub fn new(delivered: Option<Timestamp>) -> Self {
        Self {
            delivered,
            last: None,
            current: None,
        }
    }

    /// Where to start reading after a gap. `None` if there is nothing to go on
    /// from.
    pub fn since(&self) -> Option<Timestamp> {
        let current = self.current.as_ref().map(|candle| candle.open_time);
        current.or(self.delivered)
    }

    /// Returns the candles that are over, oldest first.
    pub fn add(&mut self, candle: Candle) -> Vec<Candle> {
        if self.delivered >= Some(candle.open_time) {
            if self.delivered == Some(candle.open_time) {
                self.last = Some(candle);
            }
            return Vec::new();
        }
        let mut over = Vec::new();
        if let Some(current) = self.current.take() {
            if candle.open_time <= current.open_time {
                // The one with fewer trades is older.
                let is_newer =
                    candle.open_time == current.open_time && candle.trades >= current.trades;
                self.current = Some(if is_newer { candle } else { current });
                return Vec::new();
            }
            over.push(current);
        }
        while let Some(empty) = over
            .last()
            .or(self.last.as_ref())
            .and_then(|last| empty_between(last, &candle))
        {
            over.push(empty);
        }
        if let Some(last) = over.last() {
            self.delivered = Some(last.open_time);
        }
        self.last = None;
        self.current = Some(candle);
        over
    }
}

/// The candle after `last`, if no trade happened during it. `candleSnapshot`
/// returns the same: flat at the last price, with no volume.
fn empty_between(last: &Candle, next: &Candle) -> Option<Candle> {
    let open_time = last.close_time + 1;
    let length = last.close_time - last.open_time;
    // Months differ in length. A month without a trade does not happen.
    let same_length = next.close_time - next.open_time == length;
    (open_time < next.open_time && same_length).then(|| Candle {
        open_time,
        close_time: open_time + length,
        open: last.close,
        high: last.close,
        low: last.close,
        volume: rust_decimal::Decimal::ZERO,
        trades: 0,
        ..last.clone()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::WireCandle;
    use keeper_events::{CandleInterval, Liquidity, Side};
    use rust_decimal::Decimal;

    fn fill(time: Timestamp, trade_id: u64) -> Fill {
        Fill {
            order_id: 1,
            cloid: None,
            twap_id: None,
            market: "BTC".into(),
            side: Side::Buy,
            price: Decimal::ONE,
            size: Decimal::ONE,
            fee: Decimal::ZERO,
            fee_token: "USDC".into(),
            closed_pnl: Decimal::ZERO,
            liquidity: Liquidity::Taker,
            trade_id,
            time,
        }
    }

    fn ids(fills: &[Fill]) -> Vec<u64> {
        fills.iter().map(|fill| fill.trade_id).collect()
    }

    #[test]
    fn fills_come_once_and_in_order() {
        let mut fills = Fills::new(1_000);
        let first = fills.add(vec![fill(2_000, 2), fill(999, 0), fill(1_000, 1)]);
        assert_eq!(ids(&first), [1, 2]);
        // The same millisecond, another trade.
        let second = fills.add(vec![fill(2_000, 2), fill(2_000, 3), fill(1_000, 1)]);
        assert_eq!(ids(&second), [3]);
        // Late, but not too late.
        assert_eq!(ids(&fills.add(vec![fill(1_500, 4)])), [4]);
    }

    #[test]
    fn same_trade_id_in_another_market_is_another_trade() {
        let mut fills = Fills::new(0);
        let other = Fill {
            market: "ETH".into(),
            ..fill(5, 7)
        };
        assert_eq!(fills.add(vec![fill(5, 7), other]).len(), 2);
    }

    #[test]
    fn fills_look_back_a_minute_and_forget_the_rest() {
        let mut fills = Fills::new(0);
        fills.add((0..500).map(|id| fill(id * 1_000, id)).collect());
        assert_eq!(fills.since(), 499_000 - OVERLAP);
        assert_eq!(fills.seen.len(), 61);
        assert!(
            fills
                .add(vec![fill(439_000, 439), fill(1_000, 1)])
                .is_empty()
        );
    }

    #[test]
    fn history_that_starts_after_the_last_fill_is_cut_off() {
        let mut fills = Fills::new(0);
        assert!(!fills.is_cut_off(&[fill(9_000, 9)]));
        assert!(fills.is_cut_off(&vec![fill(9_000, 9); FILLS_KEPT]));
        fills.add(vec![fill(5_000, 5)]);
        assert!(!fills.is_cut_off(&[]));
        assert!(!fills.is_cut_off(&[fill(5_000, 5), fill(9_000, 9)]));
        assert!(fills.is_cut_off(&[fill(9_000, 9)]));
    }

    fn update(time: Timestamp, status: OrderStatus, remaining: i64) -> OrderUpdate {
        OrderUpdate {
            order_id: 1,
            cloid: None,
            market: "BTC".into(),
            status: Some(status),
            remaining_size: Decimal::new(remaining, 0),
            detail: format!("{status:?}"),
            time,
        }
    }

    #[test]
    fn order_only_moves_forward() {
        use OrderStatus::{Canceled, Filled, Open, Triggered};
        let mut orders = Orders::new(100);
        let news = [
            (update(100, Open, 0), true),
            (update(100, Open, 0), false),
            // Two changes within a millisecond, and both again from the history.
            (update(200, Triggered, 5), true),
            (update(200, Open, 5), true),
            (update(100, Open, 0), false),
            (update(200, Triggered, 5), false),
            (update(200, Open, 5), false),
            (update(300, Filled, 0), true),
            // The history was ahead of the live messages.
            (update(300, Open, 5), false),
            (update(400, Canceled, 5), false),
        ];
        for (update, is_news) in news {
            let expected = is_news.then(|| update.clone());
            assert_eq!(orders.add(update.clone()), expected, "{update:?}");
        }
    }

    #[test]
    fn an_order_ends_before_the_stop_attached_to_it() {
        use OrderStatus::{Canceled, Filled, Open};
        let of = |order_id, update| OrderUpdate { order_id, ..update };
        // As testnet sends it. Order 3 opens and fills at once, and 9 came earlier.
        let updates = vec![
            of(9, update(199, Open, 5)),
            of(8, update(200, Canceled, 5)),
            of(7, update(200, Canceled, 5)),
            of(3, update(200, Open, 5)),
            of(3, update(200, Filled, 0)),
        ];
        let told = Orders::new(100).add_all(updates);
        let told: Vec<_> = told
            .iter()
            .map(|update| (update.order_id, update.status.unwrap()))
            .collect();
        let expected = [
            (9, Open),
            (3, Open),
            (3, Filled),
            (7, Canceled),
            (8, Canceled),
        ];
        assert_eq!(told, expected);
    }

    #[test]
    fn old_orders_are_news_only_once_they_change() {
        let mut orders = Orders::new(100);
        assert_eq!(orders.add(update(99, OrderStatus::Open, 5)), None);
        assert!(orders.add(update(101, OrderStatus::Filled, 0)).is_some());
    }

    #[test]
    fn orders_forget_only_what_is_finished() {
        let mut orders = Orders::new(0);
        for id in 0..300 {
            let status = if id == 0 {
                OrderStatus::Open
            } else {
                OrderStatus::Filled
            };
            orders.add(OrderUpdate {
                order_id: id,
                ..update(id * 1_000, status, 0)
            });
        }
        assert_eq!(orders.known.len(), 62);
        assert!(orders.known.contains_key(&0));
        let filled = OrderUpdate {
            order_id: 5,
            ..update(5_000, OrderStatus::Filled, 0)
        };
        assert_eq!(orders.add(filled), None);
    }

    /// NEAR on testnet: `candleSnapshot` gave all three, the WebSocket only the
    /// first and the last.
    #[test]
    fn candle_without_trades_looks_like_the_one_testnet_reports() {
        let candles: [WireCandle; 3] = serde_json::from_str(
            r#"[{"t":1798261740000,"T":1798261799999,"s":"NEAR","i":"1m","o":"2.2529","c":"2.2529","h":"2.2529","l":"2.2529","v":"4.7","n":1},{"t":1798261800000,"T":1798261859999,"s":"NEAR","i":"1m","o":"2.2529","c":"2.2529","h":"2.2529","l":"2.2529","v":"0.0","n":0},{"t":1798261860000,"T":1798261919999,"s":"NEAR","i":"1m","o":"2.2438","c":"2.2438","h":"2.2438","l":"2.2438","v":"4.7","n":1}]"#,
        )
        .unwrap();
        let [first, empty, last] = candles.map(|candle| candle.0);
        let mut candles = Candles::new(None);
        assert_eq!(candles.add(first.clone()), []);
        assert_eq!(candles.add(last.clone()), [first.clone(), empty.clone()]);
        // The same after a restart, where the history ends with the first one.
        let mut restarted = Candles::new(Some(first.open_time));
        assert_eq!(restarted.add(first), []);
        assert_eq!(restarted.add(last.clone()), std::slice::from_ref(&empty));
        // The history says the same again.
        assert_eq!(candles.add(empty), []);
        assert_eq!(candles.since(), Some(last.open_time));
    }

    #[test]
    fn candle_is_replaced_by_newer_trades_only() {
        let candle = |open_time: Timestamp, trades| Candle {
            market: "BTC".into(),
            interval: CandleInterval::M1,
            open_time,
            close_time: open_time + 59_999,
            open: Decimal::ONE,
            high: Decimal::ONE,
            low: Decimal::ONE,
            close: Decimal::ONE,
            volume: Decimal::ONE,
            trades,
        };
        let mut candles = Candles::new(Some(0));
        assert_eq!(candles.add(candle(0, 9)), []);
        assert_eq!(candles.add(candle(60_000, 4)), []);
        assert_eq!(candles.add(candle(60_000, 2)), []);
        assert_eq!(candles.add(candle(120_000, 1)), [candle(60_000, 4)]);
        assert_eq!(candles.add(candle(60_000, 5)), []);
    }
}
