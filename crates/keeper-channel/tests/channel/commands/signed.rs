//! Commands that can lead to a trade.

use keeper_engine::{Hash, Obstacle};
use keeper_events::Decimal;
use keeper_protocol::context;
use keeper_protocol::sigla::keeper::command::v1::{
    CloseDeployment, ReleaseKillSwitch, ResumeDeployment, StartDeployment,
};
use keeper_protocol::sigla::keeper::status::v1::PauseReason;
use p256::ecdsa::Signature;

use super::*;
use crate::support::trading::PARAMS;

const MINUTE: i64 = 60_000;

/// What the phone and the user make of the status.
impl Stage {
    fn keeper_key(&self) -> Vec<u8> {
        hex::decode(&self.keeper.id).unwrap()
    }

    fn now(&self) -> i64 {
        let trading = self.trading.lock().unwrap();
        i64::try_from(trading.simulation.now()).unwrap()
    }

    fn engagement(&self) -> Vec<u8> {
        self.status().kill_switch.unwrap().engagement_id
    }

    fn minutes(&self, count: u32) {
        for _ in 0..count {
            self.trading.lock().unwrap().minute();
        }
    }

    /// A start of the strategy that Keeper offers.
    fn start(&self, id: u8) -> StartDeployment {
        let package = self.status().strategy_packages.remove(0);
        assert!(package.manifest.contains("Dollar-cost averaging"));
        StartDeployment {
            protocol_version: PROTOCOL_VERSION,
            command_id: vec![id; 16],
            keeper_identity_public_key: self.keeper_key(),
            issued_at_ms: self.now(),
            expires_at_ms: self.now() + 5 * MINUTE,
            engagement_id: self.engagement(),
            deployment_id: hex::decode(ID).unwrap(),
            envelope: Some(DeploymentEnvelope {
                strategy: package.strategy,
                markets: vec!["BTC".into()],
                allocated_usdc: "100.50".into(),
                max_leverage: 1,
                max_open_orders: 1,
                max_drawdown_percent: "30".into(),
                params_sha256: Hash::of(PARAMS.as_bytes()).as_bytes().to_vec(),
            }),
            params: PARAMS.into(),
        }
    }

    fn resume(&self, id: u8) -> ResumeDeployment {
        let deployment = self.status().deployments.remove(0);
        ResumeDeployment {
            protocol_version: PROTOCOL_VERSION,
            command_id: vec![id; 16],
            keeper_identity_public_key: self.keeper_key(),
            issued_at_ms: self.now(),
            expires_at_ms: self.now() + 5 * MINUTE,
            engagement_id: self.engagement(),
            deployment_id: deployment.deployment_id,
            envelope: deployment.envelope,
            pause_id: deployment.pause_id,
            accept_changed_positions: false,
        }
    }

    fn close(&self, id: u8) -> CloseDeployment {
        let deployment = self.status().deployments.remove(0);
        CloseDeployment {
            protocol_version: PROTOCOL_VERSION,
            command_id: vec![id; 16],
            keeper_identity_public_key: self.keeper_key(),
            issued_at_ms: self.now(),
            expires_at_ms: self.now() + 5 * MINUTE,
            engagement_id: self.engagement(),
            deployment_id: deployment.deployment_id,
            envelope: deployment.envelope,
        }
    }

    fn release(&self, id: u8) -> ReleaseKillSwitch {
        ReleaseKillSwitch {
            protocol_version: PROTOCOL_VERSION,
            command_id: vec![id; 16],
            keeper_identity_public_key: self.keeper_key(),
            issued_at_ms: self.now(),
            expires_at_ms: self.now() + 5 * MINUTE,
            engagement_id: self.engagement(),
        }
    }
}

fn start(command: &StartDeployment) -> CommandRequest {
    let payload = command.encode_to_vec();
    let signed = Phone::sign(PHONE, context::START_DEPLOYMENT, payload);
    request(Requested::StartDeployment(signed))
}

fn resume(command: &ResumeDeployment) -> CommandRequest {
    let payload = command.encode_to_vec();
    let signed = Phone::sign(PHONE, context::RESUME_DEPLOYMENT, payload);
    request(Requested::ResumeDeployment(signed))
}

fn close(command: &CloseDeployment) -> CommandRequest {
    let signed = Phone::sign(PHONE, context::CLOSE_DEPLOYMENT, command.encode_to_vec());
    request(Requested::CloseDeployment(signed))
}

fn release(command: &ReleaseKillSwitch) -> CommandRequest {
    let payload = command.encode_to_vec();
    let signed = Phone::sign(PHONE, context::RELEASE_KILL_SWITCH, payload);
    request(Requested::ReleaseKillSwitch(signed))
}

#[tokio::test(flavor = "multi_thread")]
async fn closing_needs_the_phone_and_its_own_signature() {
    let stage = Stage::new().await;
    let (phone, browser) = (stage.connect(PHONE).await, stage.connect(BROWSER).await);
    let command = stage.close(1);
    let good = close(&command);
    let Some(Requested::CloseDeployment(signed)) = &good.command else {
        unreachable!()
    };
    let mut bad = signed.clone();
    bad.signature[0] ^= 1;
    for forged in [
        SignedCommand {
            signature: vec![],
            ..signed.clone()
        },
        bad,
        Phone::sign(PHONE, context::RESUME_DEPLOYMENT, signed.payload.clone()),
        Phone::sign(8, context::CLOSE_DEPLOYMENT, signed.payload.clone()),
    ] {
        let refused = reason(&phone, request(Requested::CloseDeployment(forged))).await;
        assert_eq!(refused, Reason::InvalidSignature);
    }
    assert_eq!(
        reason(&browser, good.clone()).await,
        Reason::InvalidSignature
    );
    let path = stage.files.path().join("keeper.sock");
    let socket = Socket::bind(&path).unwrap();
    tokio::spawn(socket.serve(stage.keeper.desk.clone()));
    let local = local::give_command(&path, &good).await.unwrap();
    assert_eq!(rejection(local).reason(), Reason::InvalidSignature);
    assert_eq!(
        stage.status().deployments[0].state(),
        DeploymentState::Running
    );
    assert_durable(&send(&phone, good.encode_to_vec()).await);
}

/// Changes the signature of a start.
fn tamper(request: &CommandRequest, change: impl FnOnce(&mut SignedCommand)) -> CommandRequest {
    let mut request = request.clone();
    let Some(Requested::StartDeployment(signed)) = &mut request.command else {
        panic!("no start");
    };
    change(signed);
    request
}

/// The other signature that is valid for the same bytes.
fn other_s(signed: &mut SignedCommand) {
    let signature = Signature::from_slice(&signed.signature).unwrap();
    let (r, s) = signature.split_scalars();
    let other = Signature::from_scalars(r, -s).unwrap();
    signed.signature = other.to_bytes().to_vec();
}

async fn reason(session: &MuxSession, request: CommandRequest) -> Reason {
    rejection(send(session, request.encode_to_vec()).await).reason()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_signed_envelope_starts_a_deployment_that_trades() {
    let stage = Stage::with(Trading::idle).await;
    let session = stage.connect(PHONE).await;
    let command = stage.start(1);
    assert_eq!(command.engagement_id, [0; 0], "it was never engaged");
    let sent = start(&command);
    assert_durable(&send(&session, sent.encode_to_vec()).await);

    let deployment = stage.status().deployments.remove(0);
    assert_eq!(deployment.state(), DeploymentState::Running);
    assert_eq!(deployment.envelope, command.envelope, "digit for digit");
    assert_eq!(deployment.params, PARAMS);
    stage.minutes(2);
    assert_eq!(stage.fills(), 2);

    // The same bytes, and the other signature for them. Neither does anything.
    let before = stage.status();
    for sent in [sent.clone(), tamper(&sent, other_s)] {
        let rejected = rejection(send(&session, sent.encode_to_vec()).await);
        assert_eq!(rejected.reason(), Reason::DuplicateCommandId);
        assert!(rejected.earlier_result.unwrap().accepted);
    }
    // An id that was used counts, whatever else is in the command.
    let another = StartDeployment {
        deployment_id: vec![9; 16],
        ..command
    };
    let used = reason(&session, start(&another)).await;
    assert_eq!(used, Reason::DuplicateCommandId);
    assert_eq!(stage.status(), before);

    // A restart makes no difference.
    let store = Store::open(&stage.files.path().join("keeper.db")).unwrap();
    let engine = keeper_engine::Engine::open(store).unwrap();
    assert_eq!(engine.not_loaded().unwrap()[0].0, ID);
}

/// About half of what phones sign has a high S, and Keeper takes either.
#[tokio::test(flavor = "multi_thread")]
async fn a_high_s_is_as_good_as_a_low_one() {
    for is_high in [true, false] {
        let stage = Stage::with(Trading::idle).await;
        let session = stage.connect(PHONE).await;
        let sent = tamper(&start(&stage.start(1)), |signed| {
            let signature = Signature::from_slice(&signed.signature).unwrap();
            if (signature.normalize_s() != signature) != is_high {
                other_s(signed);
            }
            let signature = Signature::from_slice(&signed.signature).unwrap();
            assert_eq!(signature.normalize_s() != signature, is_high);
        });
        assert_durable(&send(&session, sent.encode_to_vec()).await);
        stage.minutes(1);
        assert_eq!(stage.fills(), 1);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_the_command_key_of_the_phone_that_sends_it_counts() {
    let stage = Stage::with(Trading::idle).await;
    let (phone, browser) = (stage.connect(PHONE).await, stage.connect(BROWSER).await);
    let before = stage.status();
    let command = stage.start(1);
    let good = start(&command);
    let payload = command.encode_to_vec();
    let by = |number, context| {
        let signed = Phone::sign(number, context, payload.clone());
        request(Requested::StartDeployment(signed))
    };
    for (what, forged) in [
        (
            "signature",
            tamper(&good, |signed| signed.signature[63] ^= 1),
        ),
        ("payload", tamper(&good, |signed| signed.payload[20] ^= 1)),
        (
            "length",
            tamper(&good, |signed| signed.signature.truncate(63)),
        ),
        ("nothing", tamper(&good, |signed| signed.signature.clear())),
        ("a key that is not pinned", by(8, context::START_DEPLOYMENT)),
        ("another kind", by(PHONE, context::RESUME_DEPLOYMENT)),
    ] {
        let reason = reason(&phone, forged).await;
        assert_eq!(reason, Reason::InvalidSignature, "{what}");
    }
    // The right signature from the wrong end.
    assert_eq!(
        reason(&browser, good.clone()).await,
        Reason::InvalidSignature
    );
    let path = stage.files.path().join("keeper.sock");
    let socket = Socket::bind(&path).unwrap();
    tokio::spawn(socket.serve(stage.keeper.desk.clone()));
    let local = local::give_command(&path, &good).await.unwrap();
    assert_eq!(rejection(local).reason(), Reason::InvalidSignature);
    assert_eq!(stage.status(), before);

    // None of that has used up the id.
    assert_durable(&send(&phone, good.encode_to_vec()).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn what_does_not_fit_starts_nothing() {
    type Change = fn(&mut StartDeployment);
    fn envelope(command: &mut StartDeployment) -> &mut DeploymentEnvelope {
        command.envelope.as_mut().unwrap()
    }
    fn strategy(command: &mut StartDeployment) -> &mut StrategyVersion {
        envelope(command).strategy.as_mut().unwrap()
    }
    /// With the right hash.
    fn params(command: &mut StartDeployment, text: &str) {
        command.params = text.into();
        envelope(command).params_sha256 = Hash::of(text.as_bytes()).as_bytes().to_vec();
    }
    let cases: [(Reason, &[Change]); 6] = [
        (
            Reason::StrategyMismatch,
            &[
                |start| strategy(start).component_sha256[0] ^= 1,
                |start| strategy(start).manifest_sha256[0] ^= 1,
                |start| strategy(start).version = "0.1.1".into(),
                |start| strategy(start).publisher = "somebody".into(),
            ],
        ),
        (
            Reason::ParamsMismatch,
            &[
                |start| envelope(start).params_sha256[0] ^= 1,
                |start| start.params.push(' '),
                |start| envelope(start).markets = vec!["ETH".into()],
                |start| params(start, r#"{"market":"BTC"}"#),
                // One program would read 25, and another one 99.
                |start| {
                    let twice = PARAMS.replacen('{', r#"{"amount_per_purchase":"99","#, 1);
                    params(start, &twice);
                },
                // The strategy itself refuses it.
                |start| params(start, &PARAMS.replace(r#""100""#, r#""20""#)),
            ],
        ),
        (
            Reason::Malformed,
            &[
                |start| start.protocol_version = 0,
                |start| start.command_id.truncate(15),
                |start| start.deployment_id.clear(),
                |start| start.keeper_identity_public_key.clear(),
                |start| start.engagement_id = vec![1; 15],
                |start| start.issued_at_ms = 0,
                |start| start.expires_at_ms = start.issued_at_ms - 1,
                |start| start.expires_at_ms = start.issued_at_ms + 5 * MINUTE + 1,
                |start| start.envelope = None,
                |start| start.params.clear(),
                |start| start.params = " ".repeat(8_193),
                |start| envelope(start).strategy = None,
                |start| envelope(start).markets.clear(),
                |start| envelope(start).markets.push("BTC".into()),
                |start| envelope(start).allocated_usdc = "0".into(),
                |start| envelope(start).allocated_usdc = "1e3".into(),
                |start| envelope(start).max_leverage = 0,
                |start| envelope(start).max_open_orders = 0,
                |start| envelope(start).max_drawdown_percent = "100.1".into(),
                |start| envelope(start).params_sha256.truncate(31),
            ],
        ),
        (
            Reason::UnsupportedVersion,
            &[|start| start.protocol_version = 2],
        ),
        (
            Reason::WrongKeeper,
            &[|start| start.keeper_identity_public_key[0] ^= 1],
        ),
        (
            Reason::Expired,
            &[
                |start| {
                    start.issued_at_ms -= 10 * MINUTE + 1;
                    start.expires_at_ms -= 10 * MINUTE + 1;
                },
                |start| {
                    start.issued_at_ms += 5 * MINUTE + 1;
                    start.expires_at_ms += 5 * MINUTE + 1;
                },
            ],
        ),
    ];
    let stage = Stage::with(Trading::idle).await;
    let session = stage.connect(PHONE).await;
    let before = stage.status();
    let mut id = 0;
    for (expected, changes) in cases {
        for (index, change) in changes.iter().enumerate() {
            id += 1;
            let mut command = stage.start(id);
            change(&mut command);
            let reason = reason(&session, start(&command)).await;
            assert_eq!(reason, expected, "change {index}");
        }
    }
    assert_eq!(stage.status(), before);

    // Of a refusal that Keeper has thought about, it remembers the reason.
    let mut again = stage.start(1);
    let rejected = rejection(send(&session, start(&again).encode_to_vec()).await);
    assert_eq!(rejected.reason(), Reason::DuplicateCommandId);
    let earlier = rejected.earlier_result.unwrap();
    assert!(!earlier.accepted);
    assert_eq!(earlier.reason(), Reason::StrategyMismatch);

    // The clocks may differ by five minutes.
    again.command_id = vec![100; 16];
    again.issued_at_ms -= 10 * MINUTE;
    again.expires_at_ms -= 10 * MINUTE;
    assert_durable(&send(&session, start(&again).encode_to_vec()).await);
}

#[tokio::test(flavor = "multi_thread")]
async fn hyperliquid_has_a_say_in_a_start() {
    let stage = Stage::with(Trading::idle).await;
    let session = stage.connect(PHONE).await;
    let set = |obstacle| stage.trading.lock().unwrap().obstacle = obstacle;
    set(Some(Obstacle::MarketInUse));
    let in_use = reason(&session, start(&stage.start(1))).await;
    assert_eq!(in_use, Reason::MarketInUse);
    set(Some(Obstacle::NotReady("agent-not-approved")));
    let sent = start(&stage.start(2)).encode_to_vec();
    let rejected = rejection(send(&session, sent.clone()).await);
    assert_eq!(rejected.reason(), Reason::NotReady);
    assert_eq!(rejected.detail, "agent-not-approved");

    // What was refused stays refused, although it could start now.
    set(None);
    let rejected = rejection(send(&session, sent).await);
    let earlier = rejected.earlier_result.unwrap();
    assert_eq!(earlier.reason(), Reason::NotReady);
    assert_eq!(stage.status().deployments, []);

    assert_durable(&send(&session, start(&stage.start(3)).encode_to_vec()).await);
    let taken = reason(&session, start(&stage.start(4))).await;
    assert_eq!(taken, Reason::DeploymentExists);
    let mut other = stage.start(5);
    other.deployment_id = vec![5; 16];
    assert_eq!(reason(&session, start(&other)).await, Reason::MarketInUse);
}

#[tokio::test(flavor = "multi_thread")]
async fn only_a_signature_takes_the_kill_switch_back() {
    let stage = Stage::new().await;
    let (phone, browser) = (stage.connect(PHONE).await, stage.connect(BROWSER).await);
    let path = stage.files.path().join("keeper.sock");
    let socket = Socket::bind(&path).unwrap();
    tokio::spawn(socket.serve(stage.keeper.desk.clone()));

    let idle = stage.release(1);
    assert_eq!(idle.engagement_id, [0; 0]);
    assert_eq!(reason(&phone, release(&idle)).await, Reason::Malformed);

    assert_durable(&send(&browser, engage(2).encode_to_vec()).await);
    let command = stage.release(3);
    let good = release(&command);
    let nobody = SignedCommand {
        payload: command.encode_to_vec(),
        signature: vec![],
    };
    let unsigned = request(Requested::ReleaseKillSwitch(nobody));
    for refused in [&good, &unsigned] {
        let answer = local::give_command(&path, refused).await.unwrap();
        assert_eq!(rejection(answer).reason(), Reason::InvalidSignature);
        let from_browser = reason(&browser, refused.clone()).await;
        assert_eq!(from_browser, Reason::InvalidSignature);
    }
    let from_phone = reason(&phone, unsigned).await;
    assert_eq!(from_phone, Reason::InvalidSignature);
    let blocked = reason(&phone, start(&stage.start(4))).await;
    assert_eq!(blocked, Reason::KillSwitchEngaged);
    assert!(stage.is_engaged());

    // Somebody engages it again, and what was signed before is worth nothing.
    assert_durable(&local::give_command(&path, &engage(5)).await.unwrap());
    assert_eq!(reason(&phone, good).await, Reason::Superseded);
    assert!(stage.is_engaged());

    let last = release(&stage.release(6)).encode_to_vec();
    assert_durable(&send(&phone, last.clone()).await);
    assert!(!stage.is_engaged());
    let again = reason(&phone, release(&stage.release(7))).await;
    assert_eq!(again, Reason::WrongState);

    // That alone lets nothing trade. The deployment has to be resumed as well.
    let bought = stage.fills();
    stage.minutes(2);
    let deployment = stage.status().deployments.remove(0);
    assert_eq!(deployment.state(), DeploymentState::Paused);
    let reasons: Vec<_> = deployment.pause_reasons().collect();
    assert_eq!(reasons, [PauseReason::KillSwitch]);
    assert_eq!(stage.fills(), bought);
    let resumed = resume(&stage.resume(9)).encode_to_vec();
    assert_durable(&send(&phone, resumed).await);
    stage.minutes(2);
    assert!(stage.fills() > bought);

    // A repeat does not take back the next engagement.
    assert_durable(&send(&browser, engage(8).encode_to_vec()).await);
    let repeated = rejection(send(&phone, last).await);
    assert_eq!(repeated.reason(), Reason::DuplicateCommandId);
    assert!(stage.is_engaged());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pause_ends_with_the_envelope_it_began_with() {
    let stage = Stage::new().await;
    let (phone, browser) = (stage.connect(PHONE).await, stage.connect(BROWSER).await);
    stage.minutes(1);
    let running = reason(&phone, resume(&stage.resume(1))).await;
    assert_eq!(running, Reason::Malformed, "there is no pause to name");

    assert_durable(&send(&browser, pause(2, ID).encode_to_vec()).await);
    let early = stage.resume(3);
    assert_durable(&send(&browser, pause(4, ID).encode_to_vec()).await);
    assert_eq!(reason(&phone, resume(&early)).await, Reason::Superseded);

    let mut unknown = stage.resume(5);
    unknown.deployment_id = vec![5; 16];
    let unknown = reason(&phone, resume(&unknown)).await;
    assert_eq!(unknown, Reason::UnknownDeployment);

    let changes: [fn(&mut DeploymentEnvelope); 4] = [
        // The same number, but not what the user saw.
        |envelope| envelope.allocated_usdc = "100.5".into(),
        |envelope| envelope.max_leverage = 2,
        |envelope| envelope.markets.push("ETH".into()),
        |envelope| envelope.params_sha256[0] ^= 1,
    ];
    for (id, change) in (10..).zip(changes) {
        let mut command = stage.resume(id);
        change(command.envelope.as_mut().unwrap());
        let reason = reason(&phone, resume(&command)).await;
        assert_eq!(reason, Reason::EnvelopeMismatch);
    }

    // The user has bought something in the meantime.
    stage.trading.lock().unwrap().by_hand = Decimal::new(5, 4);
    stage.trading.lock().unwrap().obstacle = Some(Obstacle::NotReady("agent-expired"));
    let changed = reason(&phone, resume(&stage.resume(20))).await;
    assert_eq!(changed, Reason::PositionMismatch);
    let mut accepted = stage.resume(21);
    accepted.accept_changed_positions = true;
    let rejected = rejection(send(&phone, resume(&accepted).encode_to_vec()).await);
    assert_eq!(rejected.reason(), Reason::NotReady);
    assert_eq!(rejected.detail, "agent-expired");
    stage.trading.lock().unwrap().obstacle = None;
    assert_eq!(stage.fills(), 1);
    accepted.command_id = vec![22; 16];
    assert_durable(&send(&phone, resume(&accepted).encode_to_vec()).await);

    let status = stage.status();
    assert_eq!(status.deployments[0].state(), DeploymentState::Running);
    assert_eq!(status.ledgers[0].positions[0].size, "0.00099");
    let again = reason(&phone, resume(&stage.resume(23))).await;
    assert_eq!(again, Reason::WrongState);
    stage.minutes(2);
    assert!(stage.fills() > 1);
}
