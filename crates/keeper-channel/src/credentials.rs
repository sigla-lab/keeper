//! The static key of the encrypted channel and the certificate that goes with it.
//!
//! The key is made when the program starts and again every [`RENEW_AFTER_MS`], and
//! is kept in memory only. Nothing has to last: a device that comes with an
//! earlier key gets the current certificate and tries again.

use std::sync::{Mutex, PoisonError};

use keeper_agent_key::IdentityKey;
use keeper_events::Timestamp;
use keeper_protocol::PROTOCOL_VERSION;
use keeper_protocol::prost::Message;
use keeper_protocol::sigla::keeper::identity::v1::{
    ChannelKeyCertificate, SignedChannelKeyCertificate,
};
use sigla_channel::{
    AwsLcCryptoProvider, CryptoProvider, HandshakeError, KeySelection, SecretKey32,
    StaticEnvironmentKey,
};
use zeroize::Zeroizing;

use crate::status::time;

const DAY_MS: u64 = 24 * 60 * 60 * 1_000;
/// The longest that `identity.proto` allows.
const LIFETIME_MS: u64 = 7 * DAY_MS;
const RENEW_AFTER_MS: u64 = DAY_MS;

pub struct Credentials(Mutex<Current>);

struct Current {
    key: StaticEnvironmentKey,
    certificate: SignedChannelKeyCertificate,
    issued_at: Timestamp,
}

impl Credentials {
    pub fn new(identity: &IdentityKey, now: Timestamp) -> Result<Self, HandshakeError> {
        Ok(Self(Mutex::new(Current::new(identity, now)?)))
    }

    pub fn certificate(&self) -> SignedChannelKeyCertificate {
        self.with(|current| current.certificate.clone())
    }

    /// Replaces key and certificate if it is time to. Tells whether it did.
    pub fn renew(&self, identity: &IdentityKey, now: Timestamp) -> Result<bool, HandshakeError> {
        let issued_at = self.with(|current| current.issued_at);
        // One from the future was issued while the clock was wrong. No device
        // would accept it.
        if (issued_at..issued_at + RENEW_AFTER_MS).contains(&now) {
            return Ok(false);
        }
        let next = Current::new(identity, now)?;
        self.with(|current| *current = next);
        Ok(true)
    }

    /// The answer to a device that chose this key for the handshake.
    pub fn select(&self, chosen: &[u8; 65]) -> KeySelection {
        self.with(|current| {
            if current.key.public_key == *chosen {
                KeySelection::EnvironmentKey(current.key.clone())
            } else {
                KeySelection::RefreshCertificate(current.certificate.encode_to_vec())
            }
        })
    }

    fn with<T>(&self, work: impl FnOnce(&mut Current) -> T) -> T {
        work(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl Current {
    fn new(identity: &IdentityKey, now: Timestamp) -> Result<Self, HandshakeError> {
        let mut scalar = Zeroizing::new([0; 32]);
        getrandom::fill(&mut *scalar).map_err(|error| HandshakeError::Crypto(error.to_string()))?;
        // About one in 2^32 random values is not a key. That is an error then, and
        // the next try succeeds.
        let public_key = AwsLcCryptoProvider.public_point_from_scalar(&scalar)?;
        let certificate = identity.certify_channel_key(&ChannelKeyCertificate {
            protocol_version: PROTOCOL_VERSION,
            channel_public_key: public_key.to_vec(),
            issued_at_ms: time(now),
            expires_at_ms: time(now + LIFETIME_MS),
        });
        Ok(Self {
            key: StaticEnvironmentKey {
                environment_id: format!("sigla-keeper/{}", keeper_id(identity)),
                public_key,
                private_scalar: SecretKey32::try_from(&scalar[..])
                    .map_err(|error| HandshakeError::Crypto(error.to_string()))?,
            },
            certificate,
            issued_at: now,
        })
    }
}

/// The name of this Keeper at the relay.
pub fn keeper_id(identity: &IdentityKey) -> String {
    hex::encode(identity.public_key().0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: Timestamp = 1_798_329_600_000;

    fn issued(credentials: &Credentials) -> ChannelKeyCertificate {
        ChannelKeyCertificate::decode(&*credentials.certificate().certificate).unwrap()
    }

    #[test]
    fn a_key_is_replaced_together_with_its_certificate() {
        let identity = IdentityKey::ephemeral().unwrap();
        let credentials = Credentials::new(&identity, NOW).unwrap();
        let first = issued(&credentials);
        assert_eq!(first.issued_at_ms, time(NOW));
        assert_eq!(first.expires_at_ms, time(NOW + LIFETIME_MS));
        let old: [u8; 65] = first.channel_public_key.clone().try_into().unwrap();
        assert!(matches!(
            credentials.select(&old),
            KeySelection::EnvironmentKey(key) if key.public_key == old
        ));

        assert!(!credentials.renew(&identity, NOW + DAY_MS - 1).unwrap());
        assert!(credentials.renew(&identity, NOW + DAY_MS).unwrap());
        let second = issued(&credentials);
        assert_ne!(second.channel_public_key, first.channel_public_key);
        let KeySelection::RefreshCertificate(replacement) = credentials.select(&old) else {
            panic!("the old key still works");
        };
        assert_eq!(replacement, credentials.certificate().encode_to_vec());
    }

    #[test]
    fn a_certificate_from_the_future_does_not_stay() {
        let identity = IdentityKey::ephemeral().unwrap();
        let credentials = Credentials::new(&identity, NOW + DAY_MS).unwrap();
        assert!(credentials.renew(&identity, NOW).unwrap());
        assert_eq!(issued(&credentials).issued_at_ms, time(NOW));
    }
}
