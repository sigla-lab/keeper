//! Hyperliquid wire format, action hashing and signing.
//!
//! Build an [`L1Request`] (trading, signed by an agent key or the account key)
//! or a [`UserRequest`] (moving funds and granting rights, signed by the account
//! key only), sign it with a [`Signer`], send [`SignedRequest::body`] to
//! `/exchange`, and pass the answer to [`SignedRequest::read_response`].
//!
//! The crate opens no connection, stores no key and picks no nonce. It depends
//! on no other crate in this workspace, so that other programs can use it on its
//! own.
//!
//! Official documentation:
//! <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/exchange-endpoint>
//! and
//! <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/signing>.
//! It does not describe how the bytes are put together. That follows the official
//! Python SDK, and `vectors/` holds the proof.
#![forbid(unsafe_code)]

mod action;
mod decimal;
mod hex_bytes;
mod request;
mod response;
mod sign;
#[cfg(test)]
mod vector_tests;

pub use action::{
    Action, Builder, Cancel, CancelByCloid, Grouping, Modify, OidOrCloid, Order, OrderType, Tif,
    Tpsl, Twap, TwapBounds, TwapTrigger, UserAction,
};
pub use decimal::{InvalidDecimal, WireDecimal};
pub use hex_bytes::{Address, Cloid, HexBytes, InvalidHex};
pub use request::{L1Request, SignedRequest, UserRequest};
pub use response::{ExchangeError, Status};
pub use sign::{InvalidKey, Network, Signer};
