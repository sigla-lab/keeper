//! The connection to Hyperliquid.
//!
//! A [`Client`] sends actions and asks about orders. It keeps to a share of
//! Hyperliquid's limits: what exceeds the share waits in a queue, where
//! [`Priority`] decides who goes first, and is never refused. A [`Feed`] delivers
//! the fills, order updates and candles of one account as [`Event`]s, across lost
//! connections and restarts.
//!
//! ```no_run
//! # use keeper_hyperliquid::{Action, L1Request, Network, Signer};
//! # use keeper_hyperliquid_client::{Client, Config, SendError};
//! # async fn example(action: Action, agent: &Signer, nonce: u64) -> Result<(), Box<dyn std::error::Error>> {
//! let client = Client::new(&Config::new(Network::Testnet))?;
//! let turn = client.turn(&action).await;
//! let request = L1Request::new(action, nonce).sign(agent, Network::Testnet);
//! match turn.send(&request).await {
//!     Ok(statuses) => println!("{statuses:?}"),
//!     Err(SendError::Unknown(_)) => println!("look the order up before going on"),
//!     Err(error) => println!("nothing happened: {error}"),
//! }
//! # Ok(())
//! # }
//! ```
//!
//! This crate holds no key and signs nothing. Types and signatures come from
//! `keeper-hyperliquid`, and what strategies see as well from `keeper-events`.
#![forbid(unsafe_code)]

mod account;
mod client;
mod event;
mod feed;
mod limiter;
mod merge;
#[cfg(test)]
mod record;
#[cfg(test)]
mod replay_tests;
#[cfg(test)]
mod stand_in;
mod transport;

pub use account::{
    AccountState, FundsMode, Leverage, Market, NamedAgent, OpenOrder, OrderState, Position,
    RequestLimit, Role,
};
pub use client::{Client, Config, ReadError, SendError, ServerTime, Turn};
pub use event::{Event, Fill, History, OrderUpdate};
pub use feed::{CandleConfig, Feed, FeedConfig};
pub use limiter::Priority;
