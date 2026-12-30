//! Keeper as a device sees it, through a relay on this machine.

mod commands;
mod pairing;
mod reset;
mod support;

use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use keeper_channel::StatusFeed;
use keeper_channel::local::{self, LocalError, Socket};
use keeper_engine::PauseReason;
use keeper_protocol::PROTOCOL_VERSION;
use keeper_protocol::prost::Message;
use keeper_protocol::sigla::keeper::status::v1::{
    self as status, DeploymentState, KillSwitchStatus, StatusRefusalReason, StatusSnapshot,
    StatusSubscribeRequest, StatusUpdate, status_update::Update,
};
use sigla_channel::{HandshakeError, MuxError};
use tokio::time::timeout;

use support::device::{Applied, ConnectError, Device, ask};
use support::relay::{Relay, Tamper};
use support::trading::{ID, PARAMS, START, Trading, markets};
use support::{Keeper, until};

const LINK: u64 = 3;
const PHONE: u8 = 7;

/// A relay, a Keeper with one paired phone, and that phone.
async fn stage(feed: &StatusFeed) -> (Relay, Keeper, Device) {
    let relay = Relay::start(LINK).await;
    let keeper = Keeper::start(&relay, &[Device::key(PHONE)], LINK, feed).await;
    let phone = Device::new(PHONE, &keeper.id);
    (relay, keeper, phone)
}

/// The time of the last change is not that of a look at the engine.
fn same(device: &Device, expected: &StatusSnapshot) {
    let status = StatusSnapshot {
        taken_at_ms: expected.taken_at_ms,
        ..device.status.clone().unwrap()
    };
    assert_eq!(status, *expected);
}

fn status_with_switch(changed_at_ms: i64) -> StatusSnapshot {
    StatusSnapshot {
        taken_at_ms: changed_at_ms,
        kill_switch: Some(KillSwitchStatus {
            changed_at_ms,
            ..KillSwitchStatus::default()
        }),
        ..StatusSnapshot::default()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paired_device_reads_a_deployment_and_follows_it() {
    let mut trading = Trading::start();
    trading.minute();
    trading.minute();
    let (relay, _keeper, mut phone) = stage(&trading.feed).await;
    let session = phone.connect(&relay.url).await.unwrap();
    let stream = phone.follow(&session).await;
    assert_eq!(
        phone.catch_up(&stream).await,
        [Applied::Snapshot, Applied::Live]
    );
    same(&phone, &trading.status());

    let snapshot = phone.status.clone().unwrap();
    let [deployment] = &snapshot.deployments[..] else {
        panic!("not one deployment");
    };
    assert_eq!(hex::encode(&deployment.deployment_id), ID);
    assert_eq!(deployment.state(), DeploymentState::Running);
    assert_eq!(deployment.params, PARAMS);
    assert_eq!(deployment.started_at_ms, START as i64);
    let envelope = deployment.envelope.as_ref().unwrap();
    assert_eq!(envelope.allocated_usdc, "100.50", "digit for digit");
    let [ledger] = &snapshot.ledgers[..] else {
        panic!("not one ledger");
    };
    assert_eq!(ledger.fills, 2);
    assert_eq!(ledger.positions[0].market, "BTC");
    assert_eq!(ledger.positions[0].size, "0.00098");
    assert_eq!(ledger.traded_usdc, "49");
    assert_eq!((ledger.open_orders, ledger.writes_in_flight), (0, 0));

    // What happens from now on comes by itself.
    trading.minute();
    let now = trading.simulation.now();
    let engine = &mut trading.simulation.engine;
    let _ = engine.pause(ID, now, PauseReason::Requested, "").unwrap();
    let _ = engine.engage_kill_switch(now);
    trading.publish();
    while phone.status.as_ref().unwrap().deployments[0].state() != DeploymentState::Paused {
        assert_eq!(phone.take_update(&stream).await, Ok(Applied::Delta));
    }
    same(&phone, &trading.status());
    let last = phone.status.clone().unwrap();
    assert_eq!(last.ledgers[0].fills, 3);
    assert!(last.kill_switch.unwrap().engaged);
    let deployment = &last.deployments[0];
    let reasons: Vec<_> = deployment.pause_reasons().collect();
    let expected = [
        status::PauseReason::Requested,
        status::PauseReason::KillSwitch,
    ];
    assert_eq!(reasons, expected);
    let pause = deployment.pause_id.clone();
    assert_eq!(pause.len(), 16);

    // It goes on, and still tells which pause was the last.
    let engine = &mut trading.simulation.engine;
    engine.release_kill_switch(now + 1).unwrap();
    let resumed = engine.resume(ID, now + 2, markets(), vec![], true);
    resumed.unwrap();
    trading.publish();
    assert_eq!(phone.take_update(&stream).await, Ok(Applied::Delta));
    let deployment = phone.status.unwrap().deployments.remove(0);
    assert_eq!(deployment.state(), DeploymentState::Running);
    assert_eq!(deployment.pause_id, pause);
    assert_eq!(deployment.started_at_ms, START as i64);
    assert_eq!(deployment.state_changed_at_ms, now as i64 + 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_sees_the_strategys_view_and_why_it_paused() {
    let trading = Trading::with_script(
        r#"start view { "rounds": 3 }
start pause missing-funds"#,
    );
    let (relay, _keeper, mut phone) = stage(&trading.feed).await;
    let session = phone.connect(&relay.url).await.unwrap();
    let stream = phone.follow(&session).await;
    assert_eq!(
        phone.catch_up(&stream).await,
        [Applied::Snapshot, Applied::Live]
    );
    let deployment = phone.status.unwrap().deployments.remove(0);
    assert_eq!(deployment.state(), DeploymentState::Paused);
    assert_eq!(
        deployment.strategy_view.as_deref(),
        Some(r#"{ "rounds": 3 }"#)
    );
    assert_eq!(deployment.resume_after_position_change, Some(false));
    assert_eq!(
        deployment.strategy_pause_reason.as_deref(),
        Some("missing-funds")
    );
    assert_eq!(
        deployment.pause_reasons().collect::<Vec<_>>(),
        [status::PauseReason::StrategyRequested]
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_is_not_paired_is_refused_in_the_handshake() {
    let feed = StatusFeed::new(StatusSnapshot::default());
    let (relay, keeper, mut phone) = stage(&feed).await;
    let mut stranger = Device::new(8, &keeper.id);
    let refused = stranger.connect(&relay.url).await;
    assert!(matches!(refused, Err(ConnectError::Channel(_))));
    until("Keeper says why", || keeper.has_said("not paired")).await;
    assert_eq!(relay.closed_by_keeper(), 1);
    // The other one does not notice.
    phone.connect(&relay.url).await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_goes_on_from_its_cursor() {
    let mut trading = Trading::start();
    let (relay, _keeper, mut phone) = stage(&trading.feed).await;
    let session = phone.connect(&relay.url).await.unwrap();
    let stream = phone.follow(&session).await;
    phone.catch_up(&stream).await;

    // The device loses its connection, and then Keeper does.
    for round in 0..2 {
        if round == 0 {
            relay.cut_clients();
        } else {
            relay.cut_keeper();
        }
        let _ = session.closed().await;
        let before = phone.cursor.unwrap();
        trading.minute();
        trading.minute();
        until("Keeper is back", || relay.is_online()).await;

        let session = phone.connect(&relay.url).await.unwrap();
        let stream = phone.follow(&session).await;
        let updates = phone.catch_up(&stream).await;
        // `apply` accepts a delta only if it is exactly the next one.
        let (live, deltas) = updates.split_last().unwrap();
        assert_eq!(*live, Applied::Live);
        assert_eq!(deltas, [Applied::Delta; 2]);
        let after = phone.cursor.unwrap();
        assert_eq!(after.generation, before.generation);
        assert_eq!(after.sequence, before.sequence + 2);
        same(&phone, &trading.status());
    }
    assert_eq!(phone.status.as_ref().unwrap().ledgers[0].fills, 4);

    // Nothing has happened since.
    let session = phone.connect(&relay.url).await.unwrap();
    let stream = phone.follow(&session).await;
    assert_eq!(phone.catch_up(&stream).await, [Applied::Live]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cursor_that_is_too_old_gets_a_snapshot() {
    let feed = StatusFeed::new(status_with_switch(1));
    let (relay, keeper, mut phone) = stage(&feed).await;
    let session = phone.connect(&relay.url).await.unwrap();
    let stream = phone.follow(&session).await;
    phone.catch_up(&stream).await;
    session.close("the test hangs up");

    // More than Keeper remembers.
    for time in 2..=1_002 {
        feed.publish(status_with_switch(time));
    }
    let session = phone.connect(&relay.url).await.unwrap();
    let stream = phone.follow(&session).await;
    let expected = [Applied::Snapshot, Applied::Live];
    assert_eq!(phone.catch_up(&stream).await, expected);
    assert_eq!(phone.cursor.unwrap().sequence, 1_002);
    same(&phone, &status_with_switch(1_002));

    // A Keeper that was started again has another history.
    drop(keeper);
    let feed = StatusFeed::new(status_with_switch(2_000));
    let keeper = Keeper::start(&relay, &[Device::key(PHONE)], LINK, &feed).await;
    let mut restarted = Device::new(PHONE, &keeper.id);
    (restarted.status, restarted.cursor) = (phone.status, phone.cursor);
    let session = restarted.connect(&relay.url).await.unwrap();
    let stream = restarted.follow(&session).await;
    assert_eq!(restarted.catch_up(&stream).await, expected);
    same(&restarted, &status_with_switch(2_000));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_changed_frame_ends_the_channel() {
    let feed = StatusFeed::new(status_with_switch(1));
    let (relay, keeper, mut phone) = stage(&feed).await;
    let broken = MuxError::Transport(HandshakeError::DecryptFailed);

    let session = phone.connect(&relay.url).await.unwrap();
    let stream = phone.follow(&session).await;
    phone.catch_up(&stream).await;
    relay.tamper(Some(Tamper::ToDevice));
    feed.publish(status_with_switch(2));
    assert_eq!(phone.take_update(&stream).await, Err(broken.clone()));
    assert_eq!(session.closed().await, broken);

    relay.tamper(None);
    let session = phone.connect(&relay.url).await.unwrap();
    let stream = phone.follow(&session).await;
    phone.catch_up(&stream).await;
    let closed = relay.closed_by_keeper();
    relay.tamper(Some(Tamper::ToKeeper));
    ask(&session, "sigla.keeper.status.v1", vec![]).await;
    until("Keeper hangs up", || relay.closed_by_keeper() > closed).await;
    session.closed().await;
    assert!(keeper.has_said(&broken.to_string()));

    // Nothing that was changed got through, and the next channel works.
    relay.tamper(None);
    let session = phone.connect(&relay.url).await.unwrap();
    let stream = phone.follow(&session).await;
    phone.catch_up(&stream).await;
    same(&phone, &status_with_switch(2));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_with_an_earlier_channel_key_gets_the_current_certificate() {
    let feed = StatusFeed::new(StatusSnapshot::default());
    let (relay, keeper, mut phone) = stage(&feed).await;
    relay.hand_out(keeper.earlier_certificate.clone());
    phone.connect(&relay.url).await.unwrap();
    assert_eq!(phone.replacements, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_link_that_was_revoked_is_not_used_again() {
    let feed = StatusFeed::new(StatusSnapshot::default());
    let (relay, keeper, mut phone) = stage(&feed).await;
    assert_eq!(relay.keepers_link(), Some(LINK));
    phone.connect(&relay.url).await.unwrap();
    relay.revoke_link();
    until("Keeper is back without a link", || {
        relay.is_online() && relay.keepers_link() == Some(0)
    })
    .await;
    assert!(keeper.has_said("ended the link"));

    // One that was revoked while Keeper was off.
    drop(keeper);
    let keeper = Keeper::start(&relay, &[], LINK, &feed).await;
    until("connected without a link", || {
        relay.keepers_link() == Some(0)
    })
    .await;
    assert!(keeper.has_said("ended the link"));
    // Nobody is pinned who could make another, so the relay lets nobody through.
    let mut phone = Device::new(PHONE, &keeper.id);
    let refused = phone.connect(&relay.url).await;
    assert!(matches!(refused, Err(ConnectError::Refused)));
}

#[tokio::test(flavor = "multi_thread")]
async fn heartbeats_go_both_ways() {
    let mut trading = Trading::start();
    let (relay, keeper, _) = stage(&trading.feed).await;
    until("a heartbeat", || relay.heartbeats().contains(&true)).await;
    let now = trading.simulation.now();
    let engine = &mut trading.simulation.engine;
    let _ = engine.pause(ID, now, PauseReason::Requested, "").unwrap();
    trading.publish();
    until("nothing trades", || {
        relay.heartbeats().last() == Some(&false)
    })
    .await;

    let tickets = relay.tickets().len();
    relay.mute(true);
    until("Keeper gives up", || keeper.has_said("went silent")).await;
    relay.mute(false);
    until("Keeper is back", || relay.tickets().len() > tickets).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn requests_that_make_no_sense_are_refused() {
    let feed = StatusFeed::new(StatusSnapshot::default());
    let (relay, _keeper, mut phone) = stage(&feed).await;
    let session = phone.connect(&relay.url).await.unwrap();
    let request = |protocol_version| StatusSubscribeRequest {
        protocol_version,
        resume_from: None,
    };
    let malformed = StatusRefusalReason::Malformed;
    let unsupported = StatusRefusalReason::UnsupportedVersion;
    for (bytes, reason, version) in [
        (vec![0xff], malformed, 0),
        (request(0).encode_to_vec(), malformed, 0),
        (request(2).encode_to_vec(), unsupported, PROTOCOL_VERSION),
    ] {
        let stream = ask(&session, "sigla.keeper.status.v1", bytes).await;
        let answer = stream.recv().await.unwrap().unwrap();
        let answer = StatusUpdate::decode(&*answer).unwrap();
        assert_eq!(answer.cursor, None);
        let Some(Update::Refused(refused)) = answer.update else {
            panic!("not refused: {answer:?}");
        };
        assert_eq!(refused.reason(), reason);
        assert_eq!(refused.min_protocol_version, version);
        assert_eq!(refused.max_protocol_version, version);
        assert_eq!(stream.recv().await, Ok(None), "closed");
    }
    // Too long, and something this version does not have.
    for (metadata, length) in [("sigla.keeper.status.v1", 1_025), ("something.else", 1)] {
        let stream = ask(&session, metadata, vec![0; length]).await;
        assert_eq!(stream.recv().await, Err(MuxError::StreamReset));
    }
    // The channel itself is fine.
    let stream = phone.follow(&session).await;
    phone.catch_up(&stream).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_log_has_no_tickets() {
    let feed = StatusFeed::new(StatusSnapshot::default());
    let (relay, keeper, mut phone) = stage(&feed).await;
    phone.connect(&relay.url).await.unwrap();
    relay.cut_keeper();
    until("two tickets", || relay.tickets().len() > 1).await;
    until("Keeper is back", || relay.is_online()).await;
    phone.connect(&relay.url).await.unwrap();
    until("everything was said", || {
        keeper.has_said("device") && keeper.has_said("hung up")
    })
    .await;
    let log = keeper.log.lock().unwrap().join("\n");
    for ticket in relay.tickets() {
        let (_, secret) = ticket.split_once('.').unwrap();
        assert!(!log.contains(secret), "{log}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_command_line_reads_the_same_status() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("keeper.sock");
    let nobody = local::read_status(&path).await;
    assert!(matches!(nobody, Err(LocalError::NotRunning(_))));

    let mut trading = Trading::start();
    let (_relay, keeper, _) = stage(&trading.feed).await;
    // What a run that was killed leaves behind.
    drop(std::os::unix::net::UnixListener::bind(&path).unwrap());
    let socket = Socket::bind(&path).unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    let serving = tokio::spawn(socket.serve(keeper.desk.clone()));
    for _ in 0..2 {
        trading.minute();
        let status = local::read_status(&path).await.unwrap();
        assert_eq!(status, trading.status());
    }
    serving.abort();
    let _ = serving.await;
    let nobody = timeout(Duration::from_secs(5), local::read_status(&path)).await;
    assert!(matches!(nobody.unwrap(), Err(LocalError::NotRunning(_))));
}

/// The device's end of `protocol/vectors/status-subscription.json`. This checks the
/// device that all other tests rely on.
#[test]
fn the_device_does_what_the_vectors_say() {
    let file = include_str!("../../../../protocol/vectors/status-subscription.json");
    let file: serde_json::Value = serde_json::from_str(file).unwrap();
    let bytes = |name: &serde_json::Value| {
        let mut messages = file["messages"].as_array().unwrap().iter();
        let message = messages.find(|m| m["name"] == *name).unwrap();
        hex::decode(message["encoded"].as_str().unwrap()).unwrap()
    };
    let snapshot = |name| StatusSnapshot::decode(&*bytes(name)).unwrap();
    for case in file["subscriptions"].as_array().unwrap() {
        let mut device = Device::new(PHONE, "");
        let request = StatusSubscribeRequest::decode(&*bytes(&case["request"])).unwrap();
        device.cursor = request.resume_from;
        device.status = (!case["before"].is_null()).then(|| snapshot(&case["before"]));
        let updates = case["updates"].as_array().unwrap().iter();
        let last = updates
            .map(|update| device.apply(StatusUpdate::decode(&*bytes(update)).unwrap()))
            .last();
        let expected = match case["result"].as_str().unwrap() {
            "live" => Applied::Live,
            "subscribe-again" => Applied::Unusable,
            other => panic!("unknown result {other}"),
        };
        assert_eq!(last, Some(expected), "{}", case["name"]);
        assert_eq!(
            device.status,
            Some(snapshot(&case["after"])),
            "{}",
            case["name"]
        );
    }
}
