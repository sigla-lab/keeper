//! Commands from a device and from the command line, as `protocol/commands.md` describes
//! them. The engine trades at a simulated exchange.

mod signed;

use std::sync::{Arc, Mutex};

use keeper_agent_key::IdentityKey;
use keeper_channel::local::{self, Socket};
use keeper_channel::{Obey, StatusFeed};
use keeper_engine::{DeviceKey, Phone as Pinned, Store};
use keeper_protocol::PROTOCOL_VERSION;
use keeper_protocol::prost::Message;
use keeper_protocol::sigla::keeper::command::v1::{
    CommandRejected, CommandRejectionReason as Reason, CommandRequest, CommandResponse,
    DeploymentEnvelope, EngageKillSwitch, PauseDeployment, SignedCommand, StrategyVersion,
    command_request::Command as Requested, command_response::Result as Answer,
};
use keeper_protocol::sigla::keeper::status::v1::{DeploymentState, StatusSnapshot};
use sigla_channel::MuxSession;

use crate::support::device::{Device, ask};
use crate::support::phone::Phone;
use crate::support::relay::Relay;
use crate::support::trading::{ID, Trading};
use crate::support::{Keeper, installation, until};

const LINK: u64 = 3;
const PHONE: u8 = 7;
const BROWSER: u8 = 9;
const STREAM: &str = "sigla.keeper.command.v1";

/// A Keeper that trades, with a phone and a browser.
struct Stage {
    files: tempfile::TempDir,
    trading: Arc<Mutex<Trading>>,
    relay: Relay,
    keeper: Keeper,
}

impl Stage {
    async fn new() -> Self {
        Self::with(Trading::on).await
    }

    async fn with(trading: impl FnOnce(Store) -> Trading) -> Self {
        let files = tempfile::tempdir().unwrap();
        let path = files.path().join("keeper.db");
        let trading = trading(Store::open(&path).unwrap());
        let trading = Arc::new(Mutex::new(trading));
        let engine = trading.clone();
        let obey: Obey = Arc::new(move |instruction| {
            let verdict = engine.lock().unwrap().obey(&instruction);
            Box::pin(async move { verdict })
        });
        let identity = IdentityKey::ephemeral().unwrap();
        let mut store = Store::open(&path).unwrap();
        store
            .set_installation(&installation(identity.public_key()))
            .unwrap();
        let phone = Pinned {
            channel_key: Device::key(PHONE),
            command_key: Phone::command_key(PHONE),
            claims_sha256: [0; 32],
            receipt: vec![],
        };
        assert!(store.pair(1, &phone, LINK).unwrap());
        let browser: DeviceKey = Device::key(BROWSER);
        store.pin_device(1, &browser).unwrap();
        let relay = Relay::start(LINK).await;
        let feed = trading.lock().unwrap().feed.clone();
        let keeper = Keeper::spawn(&relay, identity, store, &feed, obey);
        until("Keeper is online", || relay.is_online()).await;
        Self {
            files,
            trading,
            relay,
            keeper,
        }
    }

    async fn connect(&self, number: u8) -> MuxSession {
        let mut device = Device::new(number, &self.keeper.id);
        device.connect(&self.relay.url).await.unwrap()
    }

    fn status(&self) -> StatusSnapshot {
        self.trading.lock().unwrap().status()
    }

    fn is_engaged(&self) -> bool {
        self.status().kill_switch.unwrap().engaged
    }

    fn fills(&self) -> u64 {
        self.status().ledgers[0].fills
    }
}

fn request(command: Requested) -> CommandRequest {
    CommandRequest {
        protocol_version: PROTOCOL_VERSION,
        command: Some(command),
    }
}

fn pause(id: u8, deployment: &str) -> CommandRequest {
    request(Requested::PauseDeployment(PauseDeployment {
        command_id: vec![id; 16],
        deployment_id: hex::decode(deployment).unwrap(),
    }))
}

fn engage(id: u8) -> CommandRequest {
    let command_id = vec![id; 16];
    request(Requested::EngageKillSwitch(EngageKillSwitch { command_id }))
}

/// Every command that loosens something, with a signature by nobody.
fn unsigned() -> [CommandRequest; 3] {
    // As long as the longest one with its parameters.
    let command = SignedCommand {
        payload: vec![1; 9_000],
        signature: vec![1; 64],
    };
    [
        Requested::StartDeployment(command.clone()),
        Requested::ResumeDeployment(command.clone()),
        Requested::ReleaseKillSwitch(command),
    ]
    .map(request)
}

async fn send(session: &MuxSession, request: Vec<u8>) -> Answer {
    let stream = ask(session, STREAM, request).await;
    let answer = stream.recv().await.unwrap().unwrap();
    let response = CommandResponse::decode(&*answer).unwrap();
    assert_eq!(response.protocol_version, PROTOCOL_VERSION);
    response.result.unwrap()
}

fn assert_durable(answer: &Answer) {
    assert!(
        matches!(answer, Answer::Accepted(accepted) if accepted.durable),
        "{answer:?}"
    );
}

fn rejection(answer: Answer) -> CommandRejected {
    match answer {
        Answer::Rejected(rejected) => rejected,
        Answer::Accepted(_) => panic!("accepted"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_can_end_and_recover_the_settled_receipt() {
    use keeper_protocol::sigla::keeper::command::v1::EndDeployment;
    let stage = Stage::new().await;
    let session = stage.connect(BROWSER).await;
    let end = request(Requested::EndDeployment(EndDeployment {
        command_id: vec![1; 16],
        deployment_id: hex::decode(ID).unwrap(),
    }))
    .encode_to_vec();
    let answer = send(&session, end.clone()).await;
    assert_durable(&answer);
    let Answer::Accepted(accepted) = answer else {
        unreachable!()
    };
    let pending = accepted.end.unwrap();
    assert!(pending.remaining.is_none());
    let deployment = stage.status().deployments.remove(0);
    assert_eq!(deployment.state(), DeploymentState::Ended);
    let receipt = deployment.end.unwrap();
    assert_eq!(receipt.command_id, [1; 16]);
    assert!(!receipt.close_position);
    assert!(receipt.remaining.as_ref().unwrap().orders.is_empty());
    let repeated = rejection(send(&session, end).await);
    assert_eq!(repeated.reason(), Reason::DuplicateCommandId);
    let earlier = repeated.earlier_result.unwrap();
    assert_eq!(earlier.end.as_deref(), Some(&receipt));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pinned_device_stops_a_deployment() {
    for (device, command) in [(PHONE, pause(1, ID)), (BROWSER, engage(1))] {
        let stage = Stage::new().await;
        stage.trading.lock().unwrap().minute();
        assert_eq!(stage.fills(), 1);
        let session = stage.connect(device).await;
        let command = command.encode_to_vec();
        assert_durable(&send(&session, command.clone()).await);
        for _ in 0..3 {
            stage.trading.lock().unwrap().minute();
        }
        assert_eq!(stage.fills(), 1, "nothing is bought any more");
        assert_eq!(stage.status().ledgers[0].positions.len(), 1);

        // The same bytes once more, because the answer got lost.
        let before = stage.status();
        let rejected = rejection(send(&session, command).await);
        assert_eq!(rejected.reason(), Reason::DuplicateCommandId);
        assert!(rejected.earlier_result.unwrap().accepted);
        assert_eq!(stage.status(), before);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_makes_no_sense_changes_nothing() {
    let stage = Stage::new().await;
    let session = stage.connect(PHONE).await;
    let before = stage.status();
    let mut newer = engage(1);
    newer.protocol_version = 2;
    let mut unset = engage(1);
    unset.protocol_version = 0;
    let short = Requested::EngageKillSwitch(EngageKillSwitch {
        command_id: vec![1; 15],
    });
    let nameless = Requested::PauseDeployment(PauseDeployment {
        command_id: vec![1; 16],
        deployment_id: vec![],
    });
    let empty = CommandRequest {
        protocol_version: PROTOCOL_VERSION,
        command: None,
    };
    for (bytes, reason) in [
        (vec![0xff], Reason::Malformed),
        (newer.encode_to_vec(), Reason::UnsupportedVersion),
        (unset.encode_to_vec(), Reason::Malformed),
        (request(short).encode_to_vec(), Reason::Malformed),
        (request(nameless).encode_to_vec(), Reason::Malformed),
        (empty.encode_to_vec(), Reason::Malformed),
    ] {
        let rejected = rejection(send(&session, bytes).await);
        assert_eq!(rejected.reason(), reason);
    }
    assert_eq!(stage.status(), before);
}

/// Nobody can loosen anything without a signature.
#[tokio::test(flavor = "multi_thread")]
async fn commands_that_loosen_are_refused() {
    let stage = Stage::new().await;
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("keeper.sock");
    let socket = Socket::bind(&path).unwrap();
    tokio::spawn(socket.serve(stage.keeper.desk.clone()));

    assert_durable(&local::give_command(&path, &engage(1)).await.unwrap());
    assert_durable(&local::give_command(&path, &pause(2, ID)).await.unwrap());
    let before = stage.status();
    assert!(stage.is_engaged());
    assert_eq!(before.deployments[0].state(), DeploymentState::Paused);

    let (phone, browser) = (stage.connect(PHONE).await, stage.connect(BROWSER).await);
    for command in unsigned() {
        let answer = local::give_command(&path, &command).await.unwrap();
        assert_eq!(rejection(answer).reason(), Reason::InvalidSignature);
        let bytes = command.encode_to_vec();
        let rejected = rejection(send(&browser, bytes.clone()).await);
        assert_eq!(rejected.reason(), Reason::InvalidSignature);
        let rejected = rejection(send(&phone, bytes).await);
        assert_eq!(rejected.reason(), Reason::InvalidSignature);
    }
    assert_eq!(stage.status(), before);
}

/// While a code is on the screen, anybody gets into the channel.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_is_not_pinned_cannot_stop_anything() {
    let given = Arc::new(Mutex::new(0));
    let count = given.clone();
    let obey: Obey = Arc::new(move |_| {
        *count.lock().unwrap() += 1;
        Box::pin(async { None })
    });
    let identity = IdentityKey::ephemeral().unwrap();
    let mut store = Store::in_memory().unwrap();
    store
        .set_installation(&installation(identity.public_key()))
        .unwrap();
    let relay = Relay::start(0).await;
    let feed = StatusFeed::new(StatusSnapshot::default());
    let keeper = Keeper::spawn(&relay, identity, store, &feed, obey);
    until("Keeper is online", || relay.is_online()).await;
    let _invitation = keeper.access.invite().unwrap();
    until("the window is open", || relay.is_window_open()).await;

    let mut stranger = Device::new(8, &keeper.id);
    let session = stranger.connect(&relay.url).await.unwrap();
    let stream = ask(&session, STREAM, engage(1).encode_to_vec()).await;
    assert!(!matches!(stream.recv().await, Ok(Some(_))));
    session.closed().await;
    assert_eq!(*given.lock().unwrap(), 0);
}
