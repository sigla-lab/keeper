//! `protocol/vectors`, checked with the generated types and with crypto
//! libraries other than the ones that produced the files.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use data_encoding::{BASE32_NOPAD, HEXLOWER};
use hmac::{Hmac, KeyInit, Mac};
use keeper_protocol::prost::Message;
use keeper_protocol::sigla::keeper::{
    identity::v1 as identity, pairing::v1 as pairing, relay::v1 as relay,
};
use keeper_protocol::{PROTOCOL_VERSION, context, signing_input};
use prost_reflect::{DescriptorPool, DynamicMessage, SerializeOptions};
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
struct VectorFile {
    messages: Vec<MessageVector>,
    signatures: Vec<SignatureVector>,
}

#[derive(Deserialize)]
struct MessageVector {
    name: String,
    #[serde(rename = "type")]
    message_type: String,
    json: serde_json::Value,
    encoded: String,
}

#[derive(Deserialize)]
struct SignatureVector {
    name: String,
    #[serde(rename = "type")]
    message_type: String,
    context: String,
    algorithm: String,
    public_key: String,
    payload: String,
    signature: String,
    valid: bool,
    reencodes_differently: bool,
}

fn protocol_dir() -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../protocol")
}

fn read(area: &str) -> String {
    std::fs::read_to_string(protocol_dir().join(format!("vectors/{area}.json"))).unwrap()
}

fn load(area: &str) -> VectorFile {
    serde_json::from_str(&read(area)).unwrap()
}

fn hex(text: &str) -> Vec<u8> {
    HEXLOWER.decode(text.as_bytes()).unwrap()
}

fn pool() -> DescriptorPool {
    let root = protocol_dir().join("proto");
    let files = ["identity", "pairing", "relay"]
        .map(|area| root.join(format!("sigla/keeper/{area}/v1/{area}.proto")));
    DescriptorPool::from_file_descriptor_set(protox::compile(files, [root]).unwrap()).unwrap()
}

/// Decodes with the generated type and encodes the result again.
fn reencode(message_type: &str, bytes: &[u8]) -> Vec<u8> {
    fn through<T: Message + Default>(bytes: &[u8]) -> Vec<u8> {
        T::decode(bytes).unwrap().encode_to_vec()
    }
    match message_type.strip_prefix("sigla.keeper.").unwrap() {
        "identity.v1.AgentAttestation" => through::<identity::AgentAttestation>(bytes),
        "identity.v1.SignedAgentAttestation" => through::<identity::SignedAgentAttestation>(bytes),
        "identity.v1.ChannelKeyCertificate" => through::<identity::ChannelKeyCertificate>(bytes),
        "identity.v1.SignedChannelKeyCertificate" => {
            through::<identity::SignedChannelKeyCertificate>(bytes)
        }
        "pairing.v1.PairingInvite" => through::<pairing::PairingInvite>(bytes),
        "pairing.v1.PairingClaims" => through::<pairing::PairingClaims>(bytes),
        "pairing.v1.PairingRequest" => through::<pairing::PairingRequest>(bytes),
        "pairing.v1.PairingResponse" => through::<pairing::PairingResponse>(bytes),
        "pairing.v1.PairingReceipt" => through::<pairing::PairingReceipt>(bytes),
        "relay.v1.TicketClaims" => through::<relay::TicketClaims>(bytes),
        "relay.v1.IssueTicketRequest" => through::<relay::IssueTicketRequest>(bytes),
        "relay.v1.IssueTicketResponse" => through::<relay::IssueTicketResponse>(bytes),
        "relay.v1.KeeperToRelay" => through::<relay::KeeperToRelay>(bytes),
        "relay.v1.RelayToKeeper" => through::<relay::RelayToKeeper>(bytes),
        "relay.v1.ClientToRelay" => through::<relay::ClientToRelay>(bytes),
        "relay.v1.RelayToClient" => through::<relay::RelayToClient>(bytes),
        other => panic!("no Rust type listed for {other}"),
    }
}

fn check_messages(area: &str) {
    let pool = pool();
    let vectors = load(area).messages;
    let mut seen = BTreeSet::new();
    for vector in &vectors {
        let name = &vector.name;
        let bytes = hex(&vector.encoded);
        assert_eq!(
            reencode(&vector.message_type, &bytes),
            bytes,
            "{name}: Rust round trip"
        );

        let descriptor = pool.get_message_by_name(&vector.message_type).unwrap();
        let decoded = DynamicMessage::decode(descriptor.clone(), bytes.as_slice()).unwrap();
        let json = decoded
            .serialize_with_options(serde_json::value::Serializer, &SerializeOptions::new())
            .unwrap();
        assert_eq!(json, vector.json, "{name}: bytes to JSON");
        let from_json = DynamicMessage::deserialize(descriptor, &vector.json).unwrap();
        assert_eq!(from_json.encode_to_vec(), bytes, "{name}: JSON to bytes");
        seen.insert(vector.message_type.as_str());
    }
    // Every message with a version of its own has at least one example.
    let package = format!("sigla.keeper.{area}.v1");
    for message in pool.all_messages() {
        if message.package_name() == package
            && message.get_field_by_name("protocol_version").is_some()
        {
            assert!(
                seen.contains(message.full_name()),
                "no vector for {}",
                message.full_name()
            );
        }
    }
}

fn verifies(vector: &SignatureVector, payload: &[u8]) -> bool {
    let input = signing_input(&vector.context, payload);
    let (key, signature) = (hex(&vector.public_key), hex(&vector.signature));
    match vector.algorithm.as_str() {
        "ed25519" => {
            let key = ed25519_dalek::VerifyingKey::try_from(key.as_slice()).unwrap();
            let signature = ed25519_dalek::Signature::from_slice(&signature).unwrap();
            key.verify_strict(&input, &signature).is_ok()
        }
        "ecdsa-p256" => {
            use p256::ecdsa::signature::Verifier;
            let key = p256::ecdsa::VerifyingKey::from_sec1_bytes(&key).unwrap();
            let signature = p256::ecdsa::Signature::from_slice(&signature).unwrap();
            key.verify(&input, &signature).is_ok()
        }
        other => panic!("unknown algorithm {other}"),
    }
}

fn check_signatures(area: &str) {
    for vector in &load(area).signatures {
        let name = &vector.name;
        let payload = hex(&vector.payload);
        let expected_context = match vector.message_type.rsplit('.').next().unwrap() {
            "AgentAttestation" => context::AGENT_ATTESTATION,
            "ChannelKeyCertificate" => context::CHANNEL_KEY,
            "PairingReceipt" => context::PAIRING_RECEIPT,
            "TicketClaims" => context::RELAY_TICKET,
            "PairingClaims" => context::PAIRING_CLAIMS,
            other => panic!("{other} is not a signed payload"),
        };
        assert_eq!(vector.context, expected_context, "{name}");
        assert_eq!(verifies(vector, &payload), vector.valid, "{name}");

        let reencoded = reencode(&vector.message_type, &payload);
        assert_eq!(reencoded != payload, vector.reencodes_differently, "{name}");
        if vector.reencodes_differently {
            assert!(
                vector.valid && !verifies(vector, &reencoded),
                "{name}: re-encoding must break it"
            );
        }
    }
}

#[test]
fn identity_messages() {
    check_messages("identity");
}

#[test]
fn pairing_messages() {
    check_messages("pairing");
}

#[test]
fn relay_messages() {
    check_messages("relay");
}

#[test]
fn identity_signatures() {
    check_signatures("identity");
}

#[test]
fn pairing_signatures() {
    check_signatures("pairing");
}

#[test]
fn relay_signatures() {
    check_signatures("relay");
}

/// The definitions under "Values" in `protocol/pairing.md`.
#[test]
fn pairing_values() {
    #[derive(Deserialize)]
    struct PairingFile {
        derived: BTreeMap<String, String>,
        messages: Vec<MessageVector>,
    }
    let PairingFile { derived, messages } = serde_json::from_str(&read("pairing")).unwrap();
    let bytes = |name: &str| hex(&messages.iter().find(|m| m.name == name).unwrap().encoded);

    let invite_bytes = bytes("invite");
    assert_eq!(invite_bytes.len(), 77);
    let encoded = derived["code_text"]
        .strip_prefix("SIGLA-KEEPER-PAIR.")
        .unwrap();
    assert_eq!(
        BASE32_NOPAD.decode(encoded.as_bytes()).unwrap(),
        invite_bytes
    );
    let invite = pairing::PairingInvite::decode(invite_bytes.as_slice()).unwrap();
    assert_eq!(invite.protocol_version, PROTOCOL_VERSION);
    assert_eq!(hex(&derived["invite_secret"]), invite.secret);
    assert_eq!(
        format!("{invite:?}"),
        "PairingInvite { .. }",
        "the secret must not be printed"
    );
    let keeper_id = HEXLOWER.encode(&invite.identity_public_key);
    assert_eq!(derived["keeper_id"], keeper_id);
    assert_eq!(
        derived["channel_target_id"],
        format!("sigla-keeper/{keeper_id}")
    );

    let hmac = |context: &str, message: &[u8]| {
        let mut mac = Hmac::<Sha256>::new_from_slice(&invite.secret).unwrap();
        mac.update(&signing_input(context, message));
        mac.finalize().into_bytes()
    };
    let claims_bytes = bytes("claims");
    let invite_id = &hmac("sigla-keeper/v1/pairing-invite-id", b"")[..16];
    let proof = hmac("sigla-keeper/v1/pairing-proof", &claims_bytes);
    let code = hmac("sigla-keeper/v1/pairing-code", &claims_bytes);
    let code = u64::from_be_bytes(code[..8].try_into().unwrap()) % 1_000_000;
    assert_eq!(hex(&derived["invite_id"]), invite_id);
    assert_eq!(hex(&derived["invite_proof"]), proof.as_slice());
    assert_eq!(derived["verification_code"], format!("{code:06}"));

    let claims = pairing::PairingClaims::decode(claims_bytes.as_slice()).unwrap();
    assert_eq!(claims.invite_id, invite_id);
    assert_eq!(
        claims.keeper_identity_public_key,
        invite.identity_public_key
    );
    let request_bytes = bytes("request");
    assert!(request_bytes.len() <= 1024, "limit in step 4");
    let request = pairing::PairingRequest::decode(request_bytes.as_slice()).unwrap();
    assert_eq!(request.claims, claims_bytes);
    assert_eq!(request.invite_proof, proof.as_slice());
    let receipt = pairing::PairingReceipt::decode(bytes("receipt").as_slice()).unwrap();
    assert_eq!(
        receipt.claims_sha256,
        Sha256::digest(&claims_bytes).as_slice()
    );
    assert_eq!(hex(&derived["claims_sha256"]), receipt.claims_sha256);
}
