//! The last thing Keeper does for its deployments before its keys are destroyed.
//!
//! Afterwards nobody can cancel its orders but the user. So those that would open
//! something are cancelled first, and whatever stays is said out loud.

use std::fmt;
use std::rc::Rc;
use std::time::Duration;

use keeper_engine::{Engine, Ledger, Order, clock as machine};
use keeper_events::{Decimal, OrderKind, Side, Timestamp};
use keeper_hyperliquid_client::{AccountState, OpenOrder};
use tokio::time::timeout;

use crate::exchange::Exchange;
use crate::live::{Live, LiveError, Report};
use crate::remote::remote;

/// How long a reset waits for its orders to be cancelled. It must not depend on
/// Hyperliquid, or on an agent that may not be approved any more.
pub const WITHDRAW_WITHIN: Duration = Duration::from_secs(30);

/// Lets nothing open any more and waits until Hyperliquid has reported the end of every
/// order of Keeper's own that would open something, at most [`WITHDRAW_WITHIN`].
/// Positions and reduce-only orders stay, and so does the kill switch as it is.
///
/// Tells whether all of them have ended. If not, or after an error, look at
/// [`Holdings`]: the store has whatever became known.
pub async fn withdraw<X: Exchange>(
    engine: Engine,
    exchange: X,
    report: Report,
) -> Result<bool, LiveError> {
    withdraw_with_clock(engine, exchange, report, Rc::new(machine::now)).await
}

pub(crate) async fn withdraw_with_clock<X: Exchange>(
    mut engine: Engine,
    exchange: X,
    report: Report,
    wall: Rc<dyn Fn() -> Timestamp>,
) -> Result<bool, LiveError> {
    // Not the kill switch: that would outlast the reset, and a new Keeper could not
    // start anything.
    engine.halt();
    if is_withdrawn(&engine) {
        return Ok(true);
    }
    let (_nobody, commands) = remote();
    let work = async {
        let mut live = Live::with_clock(engine, exchange, commands, report, wall).await?;
        while !is_withdrawn(live.engine()) {
            live.step().await?;
        }
        Ok(true)
    };
    timeout(WITHDRAW_WITHIN, work).await.unwrap_or(Ok(false))
}

fn is_withdrawn(engine: &Engine) -> bool {
    let mut ledgers = engine.deployments().filter_map(|id| engine.ledger(id));
    ledgers.all(|ledger| ledger.sent_orders().all(|order| order.terms.reduce_only))
}

/// What Keeper's deployments have at Hyperliquid, for people.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Holdings {
    /// Hyperliquid was asked. Otherwise this is only what Keeper remembers.
    pub is_confirmed: bool,
    pub positions: Vec<(String, Decimal)>,
    /// Orders that are open.
    pub open: Vec<String>,
    /// Nobody knows whether these are open, or will be.
    pub unknown: Vec<String>,
}

impl Holdings {
    /// What the books say. Every order in them counts as open.
    #[must_use]
    pub fn remembered(books: &[Ledger]) -> Self {
        let mut found = Self::default();
        for ledger in books {
            for (name, market) in ledger.markets() {
                found.position(name, market.holding.size);
            }
            found.open.extend(ledger.sent_orders().map(describe));
        }
        found
    }

    /// What is left, after trying to cancel. `reported` is what Hyperliquid says now,
    /// or `None` if it does not answer; then no order counts as cancelled that the
    /// books do not have the end of.
    #[must_use]
    pub fn left(books: &[Ledger], reported: Option<(&[OpenOrder], &AccountState)>) -> Self {
        let Some((orders, state)) = reported else {
            let remembered = Self::remembered(books);
            return Self {
                unknown: remembered.open,
                open: Vec::new(),
                ..remembered
            };
        };
        let mut found = Self {
            is_confirmed: true,
            ..Self::default()
        };
        for ledger in books {
            for name in ledger.markets().keys() {
                let mut positions = state.positions.iter();
                if let Some(position) = positions.find(|position| position.market == *name) {
                    found.position(name, position.size);
                }
            }
            for order in ledger.sent_orders() {
                if orders
                    .iter()
                    .any(|open| crate::reconcile::matches(ledger, order, open))
                {
                    found.open.push(describe(order));
                } else {
                    // It has ended and nobody said how, or it is still on its way.
                    found.unknown.push(describe(order));
                }
            }
        }
        found
    }

    fn position(&mut self, market: &str, size: Decimal) {
        if !size.is_zero() {
            self.positions.push((market.to_owned(), size));
        }
    }

    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.positions.is_empty() && self.open.is_empty() && self.unknown.is_empty()
    }
}

impl fmt::Display for Holdings {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            return f.write_str("  no position and no order\n");
        }
        for (market, size) in &self.positions {
            writeln!(f, "  position: {} {market}", size.normalize())?;
        }
        for order in &self.open {
            writeln!(f, "  order: {order}")?;
        }
        for order in &self.unknown {
            writeln!(f, "  NOT KNOWN whether it is open: {order}")?;
        }
        Ok(())
    }
}

fn describe(order: &Order) -> String {
    let terms = &order.terms;
    let side = match terms.side {
        Side::Buy => "buy",
        Side::Sell => "sell",
    };
    let price = match &terms.kind {
        OrderKind::Limit(limit) => format!("at {}", limit.price.normalize()),
        OrderKind::Trigger(trigger) => {
            format!("when the price is {}", trigger.trigger_price.normalize())
        }
    };
    let purpose = if terms.reduce_only {
        "only reduces a position"
    } else {
        "opens a position"
    };
    format!(
        "{side} {} {} {price}, {purpose}, client order id {}",
        terms.size.normalize(),
        terms.market,
        order.cloid
    )
}
