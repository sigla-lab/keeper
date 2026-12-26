//! Deterministic core, strategy host, risk gate, execution ledger and
//! reconciliation. The only crate that decides whether an order goes out.
//!
//! So far this is the core and the host: a [`Deployment`] turns events into
//! intents and writes both to the [`Store`]. Nothing carries the intents out yet.
//!
//! The events and intents themselves are in the crate `keeper-events`.

pub mod clock;
mod deployment;
mod host;
pub mod manifest;
mod package;
pub mod replay;
mod store;

pub use deployment::{Deployment, Error, Step, TIMER_GRACE_MS};
pub use host::{Failure, FailureKind, HostError, InvalidComponent, Limits, Strategy, StrategyHost};
pub use package::{Hash, Package, PackageError};
pub use store::{LogEntry, MAX_UNSYNCED_MS, Outcome, Status, Store, StoreError};
