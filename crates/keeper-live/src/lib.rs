//! The engine and the real Hyperliquid, put together.
//!
//! [`keeper_engine::Engine`] decides and remembers, and opens no connection.
//! [`keeper_hyperliquid_client::Client`] connects, and decides nothing. A [`Live`]
//! drives the two:
//!
//! - what Hyperliquid reports goes to the engine as events;
//! - every request of the engine is signed and sent once;
//! - a request whose outcome is not known is [looked up](outcome) until it is, and
//!   never sent again;
//! - before anything goes out after a start of the program, and every few minutes
//!   from then on, positions and orders are [compared](reconcile) with the ledger.
//!   Hyperliquid is right, and a deployment that differs is paused;
//! - [commands](Remote) that stop something are carried out before anything else.
#![forbid(unsafe_code)]

mod action;
pub mod builder;
mod clock;
mod exchange;
mod live;
mod outcome;
mod reconcile;
mod remote;
mod start;
#[cfg(test)]
mod tests;
mod wind_down;

pub use action::OPENING_LIFETIME_MS;
pub use clock::MAX_SKEW_MS;
pub use exchange::{Events, Exchange, Hyperliquid};
pub use live::{Live, LiveError, Observer, Report};
pub use remote::{Commands, Remote, remote};
pub use start::{AGENT_NAME, NewDeployment, NotReady};
pub use wind_down::{Holdings, WITHDRAW_WITHIN, withdraw};
