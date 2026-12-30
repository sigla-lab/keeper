//! Compares what Hyperliquid has with what the ledger of a deployment leads to.
//!
//! In the markets of a deployment there must be nothing but its own: the position
//! that its fills add up to, its orders, and the leverage it set. Whatever else is
//! there came from the user, or Keeper has missed something. Either way the strategy
//! would go on from wrong numbers.

use std::collections::BTreeMap;

use keeper_engine::Ledger;
use keeper_events::{Decimal, Timestamp};
use keeper_hyperliquid::Cloid;
use keeper_hyperliquid_client::{AccountState, Fill, Leverage, OpenOrder, OrderUpdate, ReadError};

use crate::exchange::Exchange;

/// What Hyperliquid has, as of now.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub state: AccountState,
    pub orders: Vec<OpenOrder>,
    pub ended: Vec<OrderUpdate>,
    pub fills: Vec<Fill>,
    /// Of the markets that were asked for.
    pub leverages: BTreeMap<String, Leverage>,
    pub marks: BTreeMap<String, Decimal>,
}

impl Snapshot {
    pub async fn take(
        exchange: &impl Exchange,
        markets: impl IntoIterator<Item = String>,
    ) -> Result<Self, ReadError> {
        let mut leverages = BTreeMap::new();
        for market in markets {
            let leverage = exchange.leverage(&market).await?;
            leverages.insert(market, leverage);
        }
        Ok(Self {
            orders: exchange.open_orders().await?,
            ended: Vec::new(),
            fills: Vec::new(),
            state: exchange.state().await?,
            leverages,
            marks: BTreeMap::new(),
        })
    }

    /// A missing order may have ended without a report reaching the feed. Ask
    /// for its final status, never its size. A stale open answer is retried.
    pub async fn compare(
        exchange: &impl Exchange,
        markets: Vec<String>,
        known: Vec<(Cloid, Option<u64>)>,
        remainders: BTreeMap<u64, Timestamp>,
        recovery_markets: Vec<String>,
    ) -> Result<Self, ReadError> {
        let mut snapshot = Self::take(exchange, markets).await?;
        if let Some(&since) = remainders.values().min() {
            snapshot.fills = exchange
                .fills_since(since)
                .await?
                .into_iter()
                .filter(|fill| remainders.contains_key(&fill.order_id))
                .collect();
        }
        for (cloid, oid) in known {
            if snapshot.orders.iter().any(|open| {
                open.cloid == Some(cloid) || (open.cloid.is_none() && Some(open.order_id) == oid)
            }) {
                continue;
            }
            let Some(state) = exchange.order(cloid).await? else {
                continue;
            };
            let mut update = state.update;
            if let Some(open) = snapshot
                .orders
                .iter_mut()
                .find(|open| open.cloid.is_none() && open.order_id == update.order_id)
            {
                // The lookup identifies the book entry. Only the book supplies
                // its size, even if the lookup still describes an older state.
                open.cloid = Some(cloid);
            } else if update
                .status
                .is_some_and(keeper_events::OrderStatus::is_final)
            {
                update.cloid = Some(cloid);
                snapshot.ended.push(update);
            }
        }
        for market in recovery_markets {
            let mark = exchange.mark_price(&market).await?;
            snapshot.marks.insert(market, mark);
        }
        Ok(snapshot)
    }

    pub fn position(&self, market: &str) -> Decimal {
        let mut positions = self.state.positions.iter();
        positions
            .find(|position| position.market == market)
            .map_or(Decimal::ZERO, |position| position.size)
    }
}

/// Everything that is not as the ledger says, in words. The same difference always
/// gives the same words.
pub fn differences(ledger: &Ledger, snapshot: &Snapshot) -> Vec<String> {
    let mut found = Vec::new();
    for (name, market) in ledger.markets() {
        let (ours, theirs) = (market.holding.size, snapshot.position(name));
        if ours != theirs {
            found.push(format!(
                "the {name} position is {}, not {}",
                theirs.normalize(),
                ours.normalize()
            ));
        }
        if let (Some(ours), Some(theirs)) =
            (market.confirmed_leverage(), snapshot.leverages.get(name))
            && !(theirs.is_isolated && theirs.value == ours)
        {
            let mode = if theirs.is_isolated {
                "isolated"
            } else {
                "cross"
            };
            found.push(format!(
                "the leverage of {name} is {} {mode}, not {ours} isolated",
                theirs.value
            ));
        }
    }
    for order in &snapshot.orders {
        let is_ours = ledger.open_orders().any(|own| matches(ledger, own, order));
        if ledger.markets().contains_key(&order.market) && !is_ours {
            found.push(format!(
                "the {} order {} is not this deployment's",
                order.market, order.order_id
            ));
        }
    }
    for own in ledger.open_orders().filter(|own| own.is_placed()) {
        if !snapshot
            .orders
            .iter()
            .any(|order| matches(ledger, own, order))
        {
            let key = &own.terms.key;
            found.push(format!("the order {key} is not open any more"));
        }
    }
    found
}

pub fn matches(ledger: &Ledger, own: &keeper_engine::Order, order: &OpenOrder) -> bool {
    own.terms.market == order.market
        && match order.cloid {
            Some(cloid) => own.cloid == cloid,
            None => ledger.order_id(&own.terms.key) == Some(order.order_id),
        }
}
