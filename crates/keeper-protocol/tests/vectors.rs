//! `protocol/vectors`, checked with the generated types and with crypto
//! libraries other than the ones that produced the files.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use data_encoding::{BASE32_NOPAD, HEXLOWER};
use hmac::{Hmac, KeyInit, Mac};
use keeper_protocol::prost::Message;
use keeper_protocol::sigla::keeper::{
    command::v1 as command, identity::v1 as identity, local::v1 as local, pairing::v1 as pairing,
    relay::v1 as relay, status::v1 as status,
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
    let files = ["command", "identity", "local", "pairing", "relay", "status"]
        .map(|area| root.join(format!("sigla/keeper/{area}/v1/{area}.proto")));
    DescriptorPool::from_file_descriptor_set(protox::compile(files, [root]).unwrap()).unwrap()
}

/// Decodes with the generated type and encodes the result again.
fn reencode(message_type: &str, bytes: &[u8]) -> Vec<u8> {
    fn through<T: Message + Default>(bytes: &[u8]) -> Vec<u8> {
        T::decode(bytes).unwrap().encode_to_vec()
    }
    match message_type.strip_prefix("sigla.keeper.").unwrap() {
        "command.v1.DeploymentEnvelope" => through::<command::DeploymentEnvelope>(bytes),
        "command.v1.StartDeployment" => through::<command::StartDeployment>(bytes),
        "command.v1.ResumeDeployment" => through::<command::ResumeDeployment>(bytes),
        "command.v1.ReleaseKillSwitch" => through::<command::ReleaseKillSwitch>(bytes),
        "command.v1.CloseDeployment" => through::<command::CloseDeployment>(bytes),
        "command.v1.CommandRequest" => through::<command::CommandRequest>(bytes),
        "command.v1.CommandResponse" => through::<command::CommandResponse>(bytes),
        "identity.v1.AgentAttestation" => through::<identity::AgentAttestation>(bytes),
        "identity.v1.SignedAgentAttestation" => through::<identity::SignedAgentAttestation>(bytes),
        "identity.v1.ChannelKeyCertificate" => through::<identity::ChannelKeyCertificate>(bytes),
        "identity.v1.SignedChannelKeyCertificate" => {
            through::<identity::SignedChannelKeyCertificate>(bytes)
        }
        "local.v1.PairingCommand" => through::<local::PairingCommand>(bytes),
        "local.v1.PairingEvent" => through::<local::PairingEvent>(bytes),
        "local.v1.ResetRequest" => through::<local::ResetRequest>(bytes),
        "local.v1.ResetResponse" => through::<local::ResetResponse>(bytes),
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
        "status.v1.StatusSubscribeRequest" => through::<status::StatusSubscribeRequest>(bytes),
        "status.v1.StatusSnapshot" => through::<status::StatusSnapshot>(bytes),
        "status.v1.StatusUpdate" => through::<status::StatusUpdate>(bytes),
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
            "StartDeployment" => context::START_DEPLOYMENT,
            "ResumeDeployment" => context::RESUME_DEPLOYMENT,
            "ReleaseKillSwitch" => context::RELEASE_KILL_SWITCH,
            "CloseDeployment" => context::CLOSE_DEPLOYMENT,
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
fn command_messages() {
    check_messages("command");
}

#[test]
fn identity_messages() {
    check_messages("identity");
}

#[test]
fn local_messages() {
    check_messages("local");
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
fn status_messages() {
    check_messages("status");
    check_messages("status-subscription");
}

#[test]
fn command_signatures() {
    check_signatures("command");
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

/// The rules in `protocol/commands.md` that tie the examples together.
#[test]
fn command_values() {
    let VectorFile {
        messages,
        signatures,
    } = load("command");
    let bytes = |name: &str| hex(&messages.iter().find(|m| m.name == name).unwrap().encoded);

    let envelope = command::DeploymentEnvelope::decode(&*bytes("deployment-envelope")).unwrap();
    let start = command::StartDeployment::decode(&*bytes("start-deployment")).unwrap();
    let resume = command::ResumeDeployment::decode(&*bytes("resume-deployment")).unwrap();
    assert_eq!(start.envelope.as_ref(), Some(&envelope));
    assert_eq!(resume.envelope.as_ref(), Some(&envelope));
    assert_eq!(resume.deployment_id, start.deployment_id);
    assert_eq!(
        envelope.params_sha256,
        Sha256::digest(&start.params).as_slice()
    );
    assert_eq!(start.command_id.len(), 16);
    assert_eq!(start.deployment_id.len(), 16);

    let status = load("status").messages;
    let snapshot = status.iter().find(|m| m.name == "snapshot").unwrap();
    let update = status::StatusUpdate::decode(&*hex(&snapshot.encoded)).unwrap();
    let Some(status::status_update::Update::Snapshot(snapshot)) = update.update else {
        panic!("not a snapshot");
    };
    let package = &snapshot.strategy_packages[0];
    assert_eq!(package.strategy, envelope.strategy);
    assert_eq!(
        envelope.strategy.unwrap().manifest_sha256,
        Sha256::digest(&package.manifest).as_slice()
    );
    assert_eq!(
        snapshot.kill_switch.unwrap().engagement_id,
        start.engagement_id
    );

    // The field of the request decides which context the signature must have.
    let mut signed = 0;
    for vector in messages.iter().filter(|m| m.name.starts_with("request-")) {
        use command::command_request::Command;
        let request = command::CommandRequest::decode(&*hex(&vector.encoded)).unwrap();
        let (context, payload, command) = match request.command.unwrap() {
            Command::StartDeployment(c) => {
                (context::START_DEPLOYMENT, bytes("start-deployment"), c)
            }
            Command::ResumeDeployment(c) => {
                (context::RESUME_DEPLOYMENT, bytes("resume-deployment"), c)
            }
            Command::ReleaseKillSwitch(c) => (
                context::RELEASE_KILL_SWITCH,
                bytes("release-kill-switch"),
                c,
            ),
            Command::CloseDeployment(c) => {
                (context::CLOSE_DEPLOYMENT, bytes("close-deployment"), c)
            }
            Command::PauseDeployment(_)
            | Command::EngageKillSwitch(_)
            | Command::EndDeployment(_) => continue,
        };
        assert_eq!(command.payload, payload, "{}", vector.name);
        assert!(
            signatures.iter().any(|s| s.valid
                && s.context == context
                && hex(&s.payload) == payload
                && hex(&s.signature) == command.signature),
            "{}: no valid signature vector",
            vector.name
        );
        signed += 1;
    }
    assert_eq!(signed, 4);
}
