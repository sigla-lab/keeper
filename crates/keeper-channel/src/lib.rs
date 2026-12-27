//! How devices reach Keeper, and what they see.
//!
//! [`Service::run`] keeps a connection to the relay open. A device that connects
//! there gets a carrier, and on it an end-to-end encrypted channel, made by the
//! crate `sigla-channel`. The relay is not trusted: it can delay and drop, but not
//! read, change or let anyone in.
//!
//! - Only devices whose key is pinned get through the [handshake](credentials).
//! - The first phone is let in by a [pairing code](Invitation) that the user takes
//!   from the screen to the phone. Until it is pinned, it can do nothing else.
//! - Inside the channel, a device follows the [status](StatusFeed): one snapshot,
//!   then what changes. After a lost connection it goes on from where it was.
//! - The command line of the same machine asks the same thing through a
//!   [socket](local).
//!
//! The messages and rules are in `protocol/`. Nothing in here can place an order.
#![forbid(unsafe_code)]

mod access;
mod carrier;
mod credentials;
mod feed;
mod invite;
pub mod local;
mod pairing;
mod relay;
mod session;
mod status;
mod transport;

pub use access::{Access, Invitation, NoInvitation, Question};
pub use feed::{StatusFeed, Subscription};
pub use invite::End;
pub use relay::Service;
pub use status::{StatusError, of_engine};

/// Where the lines for the log of the program go. None has a secret in it.
pub type Report = Box<dyn Fn(&str) + Send + Sync>;
