//! Deterministic core, strategy host, risk gate, execution ledger and
//! reconciliation. The only crate that decides whether an order goes out.
//!
//! The way of an order:
//!
//! 1. A [`Deployment`] turns an event into intents and writes both to the
//!    [`Store`].
//! 2. The [gate](gate::code) compares each intent with the [`Envelope`] the user
//!    approved, the kill switch and whether the deployment is paused.
//! 3. The [`Ledger`] takes in what passes, and the [`Engine`] hands it out to be
//!    sent, once.
//! 4. What becomes of it goes back to the strategy as an event.
//!
//! Nothing in here talks to Hyperliquid. In the [`simulation`], a made-up exchange
//! takes its place.
//!
//! The events and intents themselves are in the crate `keeper-events`.

mod bounds;
pub mod clock;
mod cloid;
mod deployment;
mod engine;
mod envelope;
pub mod gate;
mod host;
mod ledger;
pub mod manifest;
mod package;
pub mod replay;
pub mod simulation;
mod store;

pub use cloid::{KEEPER, Tag};
pub use deployment::{Deployment, Error, Step, TIMER_GRACE_MS};
pub use engine::{
    Answer, Durability, Engine, KillSwitch, MAX_CLOCK_LEAD_MS, OpenWrites, Refusal, Request,
};
pub use envelope::{Envelope, StrategyVersion};
pub use host::{Failure, FailureKind, HostError, InvalidComponent, Limits, Strategy, StrategyHost};
pub use ledger::{
    Holding, Ledger, MarketState, Order, Pause, PauseCause, PauseReason, StopId, Write,
};
pub use package::{Hash, Package, PackageError};
pub use store::{
    DeviceKey, Installation, LogEntry, MAX_UNSYNCED_MS, Outcome, Phone, Status, Store, StoreError,
};
