//! Rust types for the messages in `protocol/proto`.
//!
//! Everything in [`sigla`] is generated and committed; see "Generated code" in
//! `protocol/README.md`. This crate checks no signatures. It only fixes the bytes
//! a signature covers, so that signer and verifier cannot disagree about them.

#![forbid(unsafe_code)]

use std::fmt;

include!("generated/mod.rs");

pub use prost;

// These hold a secret, so they are generated without a derived `Debug`.
impl fmt::Debug for sigla::keeper::local::v1::InviteOpened {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("InviteOpened").finish_non_exhaustive()
    }
}

impl fmt::Debug for sigla::keeper::pairing::v1::PairingInvite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingInvite").finish_non_exhaustive()
    }
}

impl fmt::Debug for sigla::keeper::relay::v1::TicketIssued {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TicketIssued").finish_non_exhaustive()
    }
}

/// The version this crate speaks, for every `protocol_version` field.
pub const PROTOCOL_VERSION: u32 = 1;

/// What a signature is about. See "Signatures" in `protocol/README.md`.
pub mod context {
    /// Payload `AgentAttestation`, signed with the identity key.
    pub const AGENT_ATTESTATION: &str = "sigla-keeper/v1/agent-attestation";
    /// Payload `ChannelKeyCertificate`, signed with the identity key.
    pub const CHANNEL_KEY: &str = "sigla-keeper/v1/channel-key";
    /// Payload `PairingReceipt`, signed with the identity key.
    pub const PAIRING_RECEIPT: &str = "sigla-keeper/v1/pairing-receipt";
    /// Payload `TicketClaims`, signed with the identity key.
    pub const RELAY_TICKET: &str = "sigla-keeper/v1/relay-ticket";
    /// Payload `PairingClaims`, signed with the command key.
    pub const PAIRING_CLAIMS: &str = "sigla-keeper/v1/pairing-claims";
    /// Payload `StartDeployment`, signed with the command key.
    pub const START_DEPLOYMENT: &str = "sigla-keeper/v1/start-deployment";
    /// Payload `ResumeDeployment`, signed with the command key.
    pub const RESUME_DEPLOYMENT: &str = "sigla-keeper/v1/resume-deployment";
    /// Payload `CloseDeployment`, signed with the command key.
    pub const CLOSE_DEPLOYMENT: &str = "sigla-keeper/v1/close-deployment";
    /// Payload `ReleaseKillSwitch`, signed with the command key.
    pub const RELEASE_KILL_SWITCH: &str = "sigla-keeper/v1/release-kill-switch";
}

/// The bytes a signature covers: `context ‖ 0x00 ‖ payload`.
///
/// `payload` must be the serialized bytes as they were received. Passing a
/// message that was parsed and serialized again breaks valid signatures.
#[must_use]
pub fn signing_input(context: &str, payload: &[u8]) -> Vec<u8> {
    [context.as_bytes(), &[0], payload].concat()
}
