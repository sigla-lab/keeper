use ed25519_dalek::{Signer, SigningKey};
use keeper_hyperliquid::HexBytes;
use keeper_protocol::prost::Message;
use keeper_protocol::sigla::keeper::{
    identity::v1::{
        AgentAttestation, ChannelKeyCertificate, SignedAgentAttestation,
        SignedChannelKeyCertificate,
    },
    pairing::v1::{PairingReceipt, SignedPairingReceipt},
    relay::v1::{SignedTicketClaims, TicketClaims},
};
use keeper_protocol::{context, signing_input};
use std::fmt;

use crate::{KeyBytes, KeyError};

/// The public half of an identity key.
pub type PublicKey = HexBytes<32>;

/// The Ed25519 key that says which Keeper this is. A paired phone has pinned its
/// public half.
///
/// It signs each kind of statement with a function of its own, which adds the
/// context that tells the kinds apart.
pub struct IdentityKey(SigningKey);

impl IdentityKey {
    /// One that is stored nowhere and gone when it is dropped. For tests.
    pub fn ephemeral() -> Result<Self, KeyError> {
        Ok(generate()?.1)
    }

    #[must_use]
    pub fn public_key(&self) -> PublicKey {
        HexBytes(self.0.verifying_key().to_bytes())
    }

    #[must_use]
    pub fn sign_ticket_claims(&self, claims: &TicketClaims) -> SignedTicketClaims {
        let claims = claims.encode_to_vec();
        SignedTicketClaims {
            signature: self.sign(context::RELAY_TICKET, &claims),
            claims,
        }
    }

    #[must_use]
    pub fn certify_channel_key(
        &self,
        certificate: &ChannelKeyCertificate,
    ) -> SignedChannelKeyCertificate {
        let certificate = certificate.encode_to_vec();
        SignedChannelKeyCertificate {
            signature: self.sign(context::CHANNEL_KEY, &certificate),
            certificate,
        }
    }

    /// Vouches for the address of the agent key.
    #[must_use]
    pub fn attest_agent(&self, attestation: &AgentAttestation) -> SignedAgentAttestation {
        let attestation = attestation.encode_to_vec();
        SignedAgentAttestation {
            signature: self.sign(context::AGENT_ATTESTATION, &attestation),
            attestation,
        }
    }

    /// Tells a phone that it is pinned.
    #[must_use]
    pub fn sign_pairing_receipt(&self, receipt: &PairingReceipt) -> SignedPairingReceipt {
        let receipt = receipt.encode_to_vec();
        SignedPairingReceipt {
            signature: self.sign(context::PAIRING_RECEIPT, &receipt),
            receipt,
        }
    }

    fn sign(&self, context: &str, payload: &[u8]) -> Vec<u8> {
        let input = signing_input(context, payload);
        self.0.sign(&input).to_bytes().to_vec()
    }
}

impl fmt::Debug for IdentityKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("IdentityKey")
            .field(&self.public_key())
            .finish()
    }
}

/// The name an identity key is stored under.
pub fn account(public_key: PublicKey) -> String {
    format!("identity {public_key}")
}

pub fn generate() -> Result<(KeyBytes, IdentityKey), KeyError> {
    let mut key = KeyBytes::default();
    getrandom::fill(&mut *key).map_err(|error| KeyError::Random(error.to_string()))?;
    let identity = IdentityKey(SigningKey::from_bytes(&key));
    Ok((key, identity))
}

pub fn check(stored: &[u8], expected: PublicKey) -> Result<IdentityKey, KeyError> {
    let key: &[u8; 32] = stored.try_into().map_err(|_| KeyError::NotAKey)?;
    let identity = IdentityKey(SigningKey::from_bytes(key));
    let found = identity.public_key();
    if found != expected {
        return Err(KeyError::WrongIdentity { expected, found });
    }
    Ok(identity)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::leaks;
    use serde_json::Value;

    /// Signs what is in `protocol/vectors` with the key given there.
    #[test]
    fn signs_like_the_vectors() {
        let file: Value =
            serde_json::from_str(include_str!("../../../protocol/vectors/identity.json")).unwrap();
        let relay: Value =
            serde_json::from_str(include_str!("../../../protocol/vectors/relay.json")).unwrap();
        let pairing: Value =
            serde_json::from_str(include_str!("../../../protocol/vectors/pairing.json")).unwrap();
        let bytes = |value: &Value| hex::decode(value.as_str().unwrap()).unwrap();
        let keys = &file["keys"]["identity"];
        let public_key = HexBytes(bytes(&keys["public_key"]).try_into().unwrap());
        let identity = check(&bytes(&keys["private_key"]), public_key).unwrap();

        let vector = |file: &Value, name: &str| {
            let all = file["signatures"].as_array().unwrap();
            let found = all.iter().find(|vector| vector["name"] == name).unwrap();
            (bytes(&found["payload"]), bytes(&found["signature"]))
        };
        let (payload, signature) = vector(&file, "channel-key");
        let certificate = ChannelKeyCertificate::decode(&*payload).unwrap();
        let signed = identity.certify_channel_key(&certificate);
        assert_eq!((signed.certificate, signed.signature), (payload, signature));

        let (payload, signature) = vector(&relay, "ticket");
        let claims = TicketClaims::decode(&*payload).unwrap();
        let signed = identity.sign_ticket_claims(&claims);
        assert_eq!((signed.claims, signed.signature), (payload, signature));

        let (payload, signature) = vector(&file, "attestation");
        let attestation = AgentAttestation::decode(&*payload).unwrap();
        let signed = identity.attest_agent(&attestation);
        assert_eq!((signed.attestation, signed.signature), (payload, signature));

        let (payload, signature) = vector(&pairing, "receipt");
        let receipt = PairingReceipt::decode(&*payload).unwrap();
        let signed = identity.sign_pairing_receipt(&receipt);
        assert_eq!((signed.receipt, signed.signature), (payload, signature));
    }

    #[test]
    fn opens_only_under_its_own_public_key() {
        let (key, identity) = generate().unwrap();
        let expected = IdentityKey::ephemeral().unwrap().public_key();
        let found = identity.public_key();
        assert_eq!(check(&key[..], found).unwrap().public_key(), found);
        assert_eq!(
            check(&key[..], expected).unwrap_err(),
            KeyError::WrongIdentity { expected, found }
        );
        assert_eq!(check(&key[1..], found).unwrap_err(), KeyError::NotAKey);
    }

    #[test]
    fn nothing_that_comes_out_holds_the_key() {
        let (key, identity) = generate().unwrap();
        let other = IdentityKey::ephemeral().unwrap().public_key();
        let error = check(&key[..], other).unwrap_err();
        let signed = identity.sign_ticket_claims(&TicketClaims::default());
        let out = format!("{identity:?} {error} {error:?} {signed:?}");
        assert!(out.contains(&identity.public_key().to_string()));
        assert_eq!(leaks::find(out.as_bytes(), &key), None);
    }
}
