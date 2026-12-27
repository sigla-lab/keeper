//! A pairing code and what can be checked with it. See "Values" and step 6 in
//! `protocol/pairing.md`.

use std::io;
use std::sync::OnceLock;
use std::time::Duration;

use aws_lc_rs::digest::{SHA256, digest};
use aws_lc_rs::hmac::{self, HMAC_SHA256};
use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED, UnparsedPublicKey};
use data_encoding::BASE32_NOPAD;
use keeper_engine::{DeviceKey, Installation};
use keeper_events::Timestamp;
use keeper_hyperliquid::{HexBytes, Network};
use keeper_protocol::prost::Message;
use keeper_protocol::sigla::keeper::identity::v1 as identity;
use keeper_protocol::sigla::keeper::pairing::v1::{
    PairingClaims, PairingInvite, PairingRejected, PairingRejectionReason as Reason, PairingRequest,
};
use keeper_protocol::{PROTOCOL_VERSION, context, signing_input};
use tokio::time::Instant;
use zeroize::Zeroizing;

use crate::status::time;

/// How long a phone can claim a code.
pub const CLAIM_WITHIN: Duration = Duration::from_secs(5 * 60);
/// How long a code that was claimed exists, counted from when it was opened.
pub const LONGEST_LIFE: Duration = Duration::from_secs(10 * 60);
/// How long the user has to compare the numbers.
pub const CONFIRM_WITHIN: Duration = Duration::from_secs(2 * 60);

const CODE_PREFIX: &str = "SIGLA-KEEPER-PAIR.";
const MAX_LABEL: usize = 64;

/// How a pairing code came to its end.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    /// The phone is pinned.
    Paired,
    /// Nobody claimed it in time, or whoever did has not come back.
    Expired,
    /// The user said no or did not answer.
    Declined,
    /// There is a newer one.
    Replaced,
}

/// The secret on the screen. Wiped when the last user of this is gone.
pub struct Invite {
    secret: Zeroizing<[u8; 32]>,
    id: [u8; 16],
    opened: Instant,
    /// Set when it ends.
    pub end: OnceLock<End>,
}

/// What a phone has proved and signed.
#[derive(Debug)]
pub struct Claims {
    /// As they were received.
    pub bytes: Vec<u8>,
    pub command_key: [u8; 65],
    /// Safe to print.
    pub label: String,
}

impl Invite {
    /// Also gives the text of the code.
    pub fn new(
        identity: HexBytes<32>,
        now: Timestamp,
        opened: Instant,
    ) -> io::Result<(Self, Zeroizing<String>)> {
        let mut secret = Zeroizing::new([0; 32]);
        getrandom::fill(&mut *secret).map_err(io::Error::other)?;
        let within = u64::try_from(CLAIM_WITHIN.as_millis()).map_err(io::Error::other)?;
        let expires_at_ms = time(now.saturating_add(within));
        Ok(Self::with_secret(secret, identity, expires_at_ms, opened))
    }

    fn with_secret(
        secret: Zeroizing<[u8; 32]>,
        identity: HexBytes<32>,
        expires_at_ms: i64,
        opened: Instant,
    ) -> (Self, Zeroizing<String>) {
        let mut message = PairingInvite {
            protocol_version: PROTOCOL_VERSION,
            identity_public_key: identity.0.to_vec(),
            secret: secret.to_vec(),
            expires_at_ms,
        };
        let encoded = Zeroizing::new(message.encode_to_vec());
        drop(Zeroizing::new(std::mem::take(&mut message.secret)));
        let mut text = Zeroizing::new(String::with_capacity(256));
        text.push_str(CODE_PREFIX);
        BASE32_NOPAD.encode_append(&encoded, &mut text);
        let mut invite = Self {
            secret,
            id: [0; 16],
            opened,
            end: OnceLock::new(),
        };
        let id = invite.hmac("sigla-keeper/v1/pairing-invite-id", b"");
        invite.id.copy_from_slice(&id.as_ref()[..16]);
        (invite, text)
    }

    /// Until when it can be claimed.
    pub fn claim_until(&self) -> Instant {
        self.opened + CLAIM_WITHIN
    }

    /// When it is over in any case.
    pub fn over_at(&self) -> Instant {
        self.opened + LONGEST_LIFE
    }

    /// Checks 1 to 7. Whether the code can still be claimed is not looked at.
    /// `device` is the key that the channel has authenticated.
    pub fn check(
        &self,
        request: &PairingRequest,
        keeper: &Installation,
        device: &DeviceKey,
    ) -> Result<Claims, PairingRejected> {
        check_version(request.protocol_version)?;
        // Before this, nothing that a stranger has made is parsed.
        let input = signing_input("sigla-keeper/v1/pairing-proof", &request.claims);
        hmac::verify(&self.key(), &input, &request.invite_proof)
            .map_err(|_| rejected(Reason::InvalidProof))?;

        let invalid = || rejected(Reason::InvalidClaims);
        let claims = PairingClaims::decode(&*request.claims).map_err(|_| invalid())?;
        check_version(claims.protocol_version)?;
        let command_key: [u8; 65] = claims
            .command_public_key
            .try_into()
            .map_err(|_| invalid())?;
        let input = signing_input(context::PAIRING_CLAIMS, &request.claims);
        let is_signed = is_signed(&command_key, &input, &request.command_key_signature);
        let account: [u8; 20] = claims.master_address.try_into().map_err(|_| invalid())?;
        if claims.device_label.len() > MAX_LABEL
            || claims.invite_id != self.id
            || claims.keeper_identity_public_key != keeper.identity.0
            || claims.device_channel_public_key != device
            || !is_signed
        {
            return Err(invalid());
        }
        match identity::Network::try_from(claims.network) {
            Ok(identity::Network::Unspecified) | Err(_) => return Err(invalid()),
            Ok(network) if network != network_of(keeper) => {
                return Err(rejected(Reason::NetworkMismatch));
            }
            Ok(_) => {}
        }
        if account != keeper.account.0 {
            return Err(rejected(Reason::AccountMismatch));
        }
        let is_printable = |c: char| c == ' ' || c.is_ascii_graphic();
        let label = claims.device_label.bytes().map(char::from);
        Ok(Claims {
            bytes: request.claims.clone(),
            command_key,
            label: label
                .map(|c| if is_printable(c) { c } else { '?' })
                .collect(),
        })
    }

    /// What both sides show.
    pub fn verification_code(&self, claims: &[u8]) -> String {
        let tag = self.hmac("sigla-keeper/v1/pairing-code", claims);
        let mut first = [0; 8];
        first.copy_from_slice(&tag.as_ref()[..8]);
        format!("{:06}", u64::from_be_bytes(first) % 1_000_000)
    }

    fn key(&self) -> hmac::Key {
        hmac::Key::new(HMAC_SHA256, &*self.secret)
    }

    fn hmac(&self, context: &str, message: &[u8]) -> hmac::Tag {
        hmac::sign(&self.key(), &signing_input(context, message))
    }
}

/// Whether the holder of a command key has signed exactly these bytes. Takes a high S as
/// well as a low one, and refuses a key that is not an uncompressed point on the curve.
pub fn is_signed(command_key: &[u8; 65], input: &[u8], signature: &[u8]) -> bool {
    command_key[0] == 0x04
        && UnparsedPublicKey::new(&ECDSA_P256_SHA256_FIXED, command_key)
            .verify(input, signature)
            .is_ok()
}

pub fn network_of(keeper: &Installation) -> identity::Network {
    match keeper.network {
        Network::Mainnet => identity::Network::Mainnet,
        Network::Testnet => identity::Network::Testnet,
    }
}

pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut hash = [0; 32];
    hash.copy_from_slice(digest(&SHA256, bytes).as_ref());
    hash
}

pub fn check_version(version: u32) -> Result<(), PairingRejected> {
    if version == PROTOCOL_VERSION {
        return Ok(());
    }
    Err(PairingRejected {
        reason: Reason::UnsupportedVersion.into(),
        min_protocol_version: PROTOCOL_VERSION,
        max_protocol_version: PROTOCOL_VERSION,
    })
}

pub fn rejected(reason: Reason) -> PairingRejected {
    PairingRejected {
        reason: reason.into(),
        ..PairingRejected::default()
    }
}

/// What a phone with this device key answers to a code. For tests.
#[cfg(test)]
pub fn request_for(invite: &Invite, keeper: &Installation, device: &DeviceKey) -> PairingRequest {
    use p256::ecdsa::{Signature, SigningKey, signature::Signer};
    let command = SigningKey::from_slice(&[9; 32]).unwrap();
    let claims = PairingClaims {
        protocol_version: PROTOCOL_VERSION,
        invite_id: invite.id.to_vec(),
        keeper_identity_public_key: keeper.identity.0.to_vec(),
        device_channel_public_key: device.to_vec(),
        command_public_key: command
            .verifying_key()
            .to_sec1_point(false)
            .as_bytes()
            .into(),
        master_address: keeper.account.0.to_vec(),
        network: network_of(keeper).into(),
        device_label: "phone".into(),
    }
    .encode_to_vec();
    let signature: Signature = command.sign(&signing_input(context::PAIRING_CLAIMS, &claims));
    PairingRequest {
        protocol_version: PROTOCOL_VERSION,
        invite_proof: invite
            .hmac("sigla-keeper/v1/pairing-proof", &claims)
            .as_ref()
            .to_vec(),
        command_key_signature: signature.to_bytes().to_vec(),
        claims,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;

    struct Vectors {
        file: Value,
        invite: Invite,
        code_text: String,
        keeper: Installation,
        device: DeviceKey,
    }

    fn bytes(value: &Value) -> Vec<u8> {
        hex::decode(value.as_str().unwrap()).unwrap()
    }

    fn fixed<const N: usize>(value: &Value) -> [u8; N] {
        bytes(value).try_into().unwrap()
    }

    impl Vectors {
        fn load() -> Self {
            let file = include_str!("../../../protocol/vectors/pairing.json");
            let file: Value = serde_json::from_str(file).unwrap();
            let identity = HexBytes(fixed(&file["keys"]["identity"]["public_key"]));
            let secret = Zeroizing::new(fixed(&file["derived"]["invite_secret"]));
            let (invite, code_text) =
                Invite::with_secret(secret, identity, 1_798_243_500_000, Instant::now());
            Self {
                invite,
                code_text: code_text.to_string(),
                keeper: Installation {
                    network: Network::Testnet,
                    account: HexBytes([0xb2; 20]),
                    agent: HexBytes([0xa1; 20]),
                    identity,
                },
                device: fixed(&file["keys"]["device_channel"]["public_key"]),
                file,
            }
        }

        fn request(&self) -> PairingRequest {
            let mut messages = self.file["messages"].as_array().unwrap().iter();
            let request = messages.find(|m| m["name"] == "request").unwrap();
            PairingRequest::decode(&*bytes(&request["encoded"])).unwrap()
        }

        /// The request with other claims, by someone who knows the secret.
        fn with_claims(&self, change: impl FnOnce(&mut PairingClaims)) -> PairingRequest {
            let mut request = self.request();
            let mut claims = PairingClaims::decode(&*request.claims).unwrap();
            change(&mut claims);
            self.sign(&mut request, claims.encode_to_vec());
            request
        }

        fn sign(&self, request: &mut PairingRequest, claims: Vec<u8>) {
            use p256::ecdsa::{Signature, SigningKey, signature::Signer};
            let proof = self.invite.hmac("sigla-keeper/v1/pairing-proof", &claims);
            request.invite_proof = proof.as_ref().to_vec();
            let key = bytes(&self.file["keys"]["command"]["private_key"]);
            let key = SigningKey::from_slice(&key).unwrap();
            let signature: Signature = key.sign(&signing_input(context::PAIRING_CLAIMS, &claims));
            request.command_key_signature = signature.to_bytes().to_vec();
            request.claims = claims;
        }

        fn reason(&self, request: &PairingRequest) -> Reason {
            let result = self.invite.check(request, &self.keeper, &self.device);
            result.unwrap_err().reason()
        }
    }

    #[test]
    fn computes_the_values_of_the_vectors() {
        let vectors = Vectors::load();
        let derived = &vectors.file["derived"];
        assert_eq!(vectors.code_text, derived["code_text"].as_str().unwrap());
        assert_eq!(vectors.invite.id.to_vec(), bytes(&derived["invite_id"]));
        let request = vectors.request();
        let claims = vectors
            .invite
            .check(&request, &vectors.keeper, &vectors.device)
            .unwrap();
        assert_eq!(claims.label, "iPhone");
        assert_eq!(claims.bytes, request.claims);
        assert_eq!(
            sha256(&claims.bytes).to_vec(),
            bytes(&derived["claims_sha256"])
        );
        assert_eq!(
            vectors.invite.verification_code(&claims.bytes),
            derived["verification_code"].as_str().unwrap()
        );
    }

    /// About half of what the hardware of phones makes.
    #[test]
    fn a_signature_with_a_high_s_is_good() {
        let vectors = Vectors::load();
        let mut signatures = vectors.file["signatures"].as_array().unwrap().iter();
        let high = signatures.find(|s| s["name"] == "claims-high-s").unwrap();
        let mut request = vectors.request();
        request.command_key_signature = bytes(&high["signature"]);
        let checked = vectors
            .invite
            .check(&request, &vectors.keeper, &vectors.device);
        checked.unwrap();
    }

    /// Each check in the order of the table, with everything before it right.
    #[test]
    fn every_check_has_its_reason() {
        let vectors = Vectors::load();
        let mut request = vectors.request();
        request.protocol_version = 2;
        let refused = vectors
            .invite
            .check(&request, &vectors.keeper, &vectors.device);
        let refused = refused.unwrap_err();
        assert_eq!(refused.reason(), Reason::UnsupportedVersion);
        assert_eq!(
            (refused.min_protocol_version, refused.max_protocol_version),
            (PROTOCOL_VERSION, PROTOCOL_VERSION)
        );

        // Without the secret, nobody learns more than that.
        let changes: [fn(&mut PairingRequest); 4] = [
            |request| *request.claims.last_mut().unwrap() ^= 1,
            |request| request.claims = vec![0xff],
            |request| request.invite_proof[0] ^= 1,
            |request| request.invite_proof.clear(),
        ];
        for change in changes {
            let mut request = vectors.request();
            change(&mut request);
            assert_eq!(vectors.reason(&request), Reason::InvalidProof);
        }

        let version = vectors.with_claims(|claims| claims.protocol_version = 2);
        assert_eq!(vectors.reason(&version), Reason::UnsupportedVersion);
        let changes: [fn(&mut PairingClaims); 10] = [
            |claims| claims.invite_id[0] ^= 1,
            |claims| claims.invite_id.clear(),
            |claims| claims.keeper_identity_public_key[0] ^= 1,
            |claims| claims.device_channel_public_key[1] ^= 1,
            |claims| claims.command_public_key[1] ^= 1,
            |claims| claims.command_public_key.truncate(33),
            |claims| claims.master_address.truncate(19),
            |claims| claims.network = 0,
            |claims| claims.network = 9,
            |claims| claims.device_label = "x".repeat(65),
        ];
        for (index, change) in changes.into_iter().enumerate() {
            let request = vectors.with_claims(change);
            let reason = vectors.reason(&request);
            assert_eq!(reason, Reason::InvalidClaims, "change {index}");
        }
        let mut garbage = vectors.request();
        vectors.sign(&mut garbage, vec![0xff]);
        assert_eq!(vectors.reason(&garbage), Reason::InvalidClaims);
        let mut unsigned = vectors.request();
        unsigned.command_key_signature[40] ^= 1;
        assert_eq!(vectors.reason(&unsigned), Reason::InvalidClaims);

        let network = vectors.with_claims(|claims| claims.network = 1);
        assert_eq!(vectors.reason(&network), Reason::NetworkMismatch);
        let account = vectors.with_claims(|claims| claims.master_address[0] ^= 1);
        assert_eq!(vectors.reason(&account), Reason::AccountMismatch);
    }

    #[test]
    fn a_label_cannot_write_to_the_terminal() {
        let vectors = Vectors::load();
        let request = vectors.with_claims(|claims| claims.device_label = "a\u{1b}[2J\né~".into());
        let claims = vectors
            .invite
            .check(&request, &vectors.keeper, &vectors.device);
        assert_eq!(claims.unwrap().label, "a?[2J???~");
    }

    #[test]
    fn no_two_codes_are_the_same() {
        let identity = HexBytes([1; 32]);
        let [first, second] = [(); 2].map(|()| {
            let now = keeper_engine::clock::now();
            let (invite, text) = Invite::new(identity, now, Instant::now()).unwrap();
            let encoded = text.strip_prefix(CODE_PREFIX).unwrap();
            let decoded = BASE32_NOPAD.decode(encoded.as_bytes()).unwrap();
            assert_eq!(decoded.len(), 77);
            invite
        });
        assert_ne!(*first.secret, *second.secret);
        assert_ne!(first.id, second.id);
    }
}
