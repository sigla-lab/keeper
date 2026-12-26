//! Compares what Hyperliquid has with what the ledger of a deployment leads to.
//!
//! In the markets of a deployment there must be nothing but its own: the position
//! that its fills add up to, its orders, and the leverage it set. Whatever else is
//! there came from the user, or Keeper has missed something. Either way the strategy
//! would go on from wrong numbers.

use std::collections::BTreeMap;

use keeper_engine::Ledger;
use keeper_events::Decimal;
use keeper_hyperliquid_client::{AccountState, Leverage, OpenOrder, ReadError};

use crate::exchange::Exchange;

/// What Hyperliquid has, as of now.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub state: AccountState,
    pub orders: Vec<OpenOrder>,
    /// Of the markets that were asked for.
    pub leverages: BTreeMap<String, Leverage>,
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
            state: exchange.state().await?,
            leverages,
        })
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
        let is_ours = ledger
            .open_orders()
            .any(|own| Some(own.cloid) == order.cloid);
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
            .any(|order| order.cloid == Some(own.cloid))
        {
            let key = &own.terms.key;
            found.push(format!("the order {key} is not open any more"));
        }
    }
    found
}
