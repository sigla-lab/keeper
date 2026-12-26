//! The engine's events and intents: what goes into a strategy and what comes
//! out of it.
//!
//! Whoever learns something from Hyperliquid turns it into an [`EventPayload`],
//! and whoever carries out writes reads an [`Intent`]. Both can do so without
//! pulling in the engine or its sandbox.
//!
//! The types mirror `protocol/wit/strategy.wit`, and `protocol/wit/README.md`
//! says what each of them means. The difference: numbers are [`Decimal`] here
//! and text there.
//!
//! The JSON form is what the event log stores and what `keeperd replay` reads.
//! Decimals are strings in it.

pub mod decimal;
mod event;
mod intent;
mod name;

pub use event::*;
pub use intent::*;
pub use name::{IntentKey, InvalidName, TimerId};
pub use rust_decimal::Decimal;

/// Milliseconds since the Unix epoch, UTC.
pub type Timestamp = u64;
