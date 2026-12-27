//! A phone that has never met this Keeper. It does what `protocol/pairing.md` says
//! about P, with crypto libraries other than Keeper's.

use data_encoding::BASE32_NOPAD;
use ed25519_dalek::{Signature, VerifyingKey};
use hmac::{Hmac, KeyInit, Mac};
use keeper_protocol::prost::Message;
use keeper_protocol::sigla::keeper::command::v1::SignedCommand;
use keeper_protocol::sigla::keeper::identity::v1::{AgentAttestation, Network};
use keeper_protocol::sigla::keeper::pairing::v1::{
    PairingAccepted, PairingClaims, PairingInvite, PairingReceipt, PairingRejectionReason,
    PairingRequest, PairingResponse, pairing_response::Result as Answer,
};
use keeper_protocol::{PROTOCOL_VERSION, context, signing_input};
use p256::ecdsa::{SigningKey, signature::Signer};
use sha2::{Digest, Sha256};
use sigla_channel::{MuxSession, MuxStream};

use super::device::{ConnectError, Device, ask};
use super::relay::{Relay, now};

pub const PAIRING_STREAM: &str = "sigla.keeper.pairing.v1";

pub struct Phone {
    pub device: Device,
    number: u8,
    pub invite: PairingInvite,
    /// What the user holds it for.
    pub claims: PairingClaims,
    /// The Keeper it trusts. `None` until it has a receipt.
    pub pinned: Option<Vec<u8>>,
}

impl Phone {
    /// Step 2. `number` makes its two keys.
    pub fn scan(number: u8, code_text: &str) -> Self {
        let encoded = code_text.strip_prefix("SIGLA-KEEPER-PAIR.").unwrap();
        let invite = BASE32_NOPAD.decode(encoded.as_bytes()).unwrap();
        assert_eq!(invite.len(), 77);
        let invite = PairingInvite::decode(&*invite).unwrap();
        assert_eq!(invite.protocol_version, PROTOCOL_VERSION);
        let keeper = invite.identity_public_key.clone();
        let claims = PairingClaims {
            protocol_version: PROTOCOL_VERSION,
            invite_id: hmac(&invite, "sigla-keeper/v1/pairing-invite-id", b"")[..16].to_vec(),
            keeper_identity_public_key: keeper.clone(),
            device_channel_public_key: Device::key(number).to_vec(),
            command_public_key: Self::command_key(number).to_vec(),
            master_address: vec![0xb2; 20],
            network: Network::Testnet.into(),
            device_label: "iPhone".into(),
        };
        Self {
            device: Device::new(number, &hex::encode(keeper)),
            number,
            invite,
            claims,
            pinned: None,
        }
    }

    fn signer(number: u8) -> SigningKey {
        SigningKey::from_slice(&[number ^ 0x40; 32]).unwrap()
    }

    pub fn command_key(number: u8) -> [u8; 65] {
        let point = Self::signer(number).verifying_key().to_sec1_point(false);
        point.as_bytes().try_into().unwrap()
    }

    /// Signs a command, after its user has confirmed it.
    pub fn sign(number: u8, context: &str, payload: Vec<u8>) -> SignedCommand {
        let input = signing_input(context, &payload);
        let signature: p256::ecdsa::Signature = Self::signer(number).sign(&input);
        SignedCommand {
            payload,
            signature: signature.to_bytes().to_vec(),
        }
    }

    /// Step 5.
    pub fn request(&self) -> PairingRequest {
        let claims = self.claims.encode_to_vec();
        let input = signing_input(context::PAIRING_CLAIMS, &claims);
        let signature: p256::ecdsa::Signature = Self::signer(self.number).sign(&input);
        PairingRequest {
            protocol_version: PROTOCOL_VERSION,
            invite_proof: hmac(&self.invite, "sigla-keeper/v1/pairing-proof", &claims).to_vec(),
            command_key_signature: signature.to_bytes().to_vec(),
            claims,
        }
    }

    /// What it shows, but only once Keeper has said `pending`.
    pub fn verification_code(&self) -> String {
        let claims = self.claims.encode_to_vec();
        let tag = hmac(&self.invite, "sigla-keeper/v1/pairing-code", &claims);
        let first = u64::from_be_bytes(tag[..8].try_into().unwrap());
        format!("{:06}", first % 1_000_000)
    }

    /// Steps 3 and 5.
    pub async fn ask_to_pair(&mut self, relay: &Relay) -> Result<Attempt, ConnectError> {
        let session = self.device.connect(&relay.url).await?;
        let request = self.request().encode_to_vec();
        let stream = ask(&session, PAIRING_STREAM, request).await;
        // As the phone's channel library does.
        stream.close();
        Ok(Attempt { session, stream })
    }

    /// Step 9. Pins Keeper if everything is right, and gives what was attested.
    pub fn accept(&mut self, accepted: PairingAccepted) -> Option<AgentAttestation> {
        let key: [u8; 32] = self.invite.identity_public_key.clone().try_into().unwrap();
        let key = VerifyingKey::from_bytes(&key).unwrap();
        let is_signed = |context, payload: &[u8], signature: &[u8]| {
            let signature = Signature::from_slice(signature).unwrap();
            let input = signing_input(context, payload);
            key.verify_strict(&input, &signature).is_ok()
        };
        let receipt = accepted.receipt?;
        let attestation = accepted.agent_attestation?;
        if !is_signed(
            context::PAIRING_RECEIPT,
            &receipt.receipt,
            &receipt.signature,
        ) || !is_signed(
            context::AGENT_ATTESTATION,
            &attestation.attestation,
            &attestation.signature,
        ) {
            return None;
        }
        let receipt = PairingReceipt::decode(&*receipt.receipt).ok()?;
        let agent = AgentAttestation::decode(&*attestation.attestation).ok()?;
        let hash = Sha256::digest(self.claims.encode_to_vec());
        let is_mine = receipt.protocol_version == PROTOCOL_VERSION
            && receipt.claims_sha256 == hash.as_slice()
            && agent.protocol_version == PROTOCOL_VERSION
            && agent.master_address == self.claims.master_address
            && agent.network == self.claims.network
            && now() < agent.expires_at_ms;
        is_mine.then(|| self.pinned = Some(key.to_bytes().to_vec()))?;
        Some(agent)
    }
}

pub struct Attempt {
    pub session: MuxSession,
    pub stream: MuxStream,
}

impl Attempt {
    /// `None` if the channel ends first.
    pub async fn next(&self) -> Option<Answer> {
        let bytes = self.stream.recv().await.ok()??;
        let response = PairingResponse::decode(&*bytes).unwrap();
        assert_eq!(response.protocol_version, PROTOCOL_VERSION);
        response.result
    }

    pub async fn pending(&self) {
        let answer = self.next().await;
        assert!(matches!(answer, Some(Answer::Pending(_))), "{answer:?}");
    }

    pub async fn accepted(&self) -> PairingAccepted {
        match self.next().await {
            Some(Answer::Accepted(accepted)) => accepted,
            other => panic!("not accepted: {other:?}"),
        }
    }

    pub async fn rejected(&self) -> PairingRejectionReason {
        match self.next().await {
            Some(Answer::Rejected(rejected)) => rejected.reason(),
            other => panic!("not rejected: {other:?}"),
        }
    }
}

fn hmac(invite: &PairingInvite, context: &str, message: &[u8]) -> [u8; 32] {
    let mut mac = Hmac::<Sha256>::new_from_slice(&invite.secret).unwrap();
    mac.update(&signing_input(context, message));
    mac.finalize().into_bytes().into()
}
