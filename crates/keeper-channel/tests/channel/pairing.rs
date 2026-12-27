//! The first phone and Keeper, as `protocol/pairing.md` describes it, through a
//! relay on this machine.

use std::sync::Arc;
use std::time::Duration;

use keeper_agent_key::IdentityKey;
use keeper_channel::local::{self, Pairing, Socket};
use keeper_channel::{End, Invitation, NoInvitation, StatusFeed};
use keeper_engine::Store;
use keeper_protocol::PROTOCOL_VERSION;
use keeper_protocol::prost::Message;
use keeper_protocol::sigla::keeper::identity::v1::{ChannelKeyCertificate, Network};
use keeper_protocol::sigla::keeper::local::v1::{PairingOutcome, pairing_event::Event};
use keeper_protocol::sigla::keeper::pairing::v1::{
    PairingRejectionReason as Reason, pairing_response::Result as Answer,
};
use keeper_protocol::sigla::keeper::status::v1::{StatusSnapshot, StatusSubscribeRequest};
use tokio::time::timeout;

use crate::support::device::{Applied, ConnectError, Device, ask};
use crate::support::phone::{Attempt, PAIRING_STREAM, Phone};
use crate::support::relay::{Linking, Relay, now};
use crate::support::{Keeper, installation, until};

const PHONE: u8 = 7;
const OTHER: u8 = 8;

/// A Keeper that nobody has paired yet, on a disk.
pub struct Stage {
    pub files: tempfile::TempDir,
    pub relay: Relay,
    pub keeper: Keeper,
}

impl Stage {
    async fn new() -> Self {
        Self::of(IdentityKey::ephemeral().unwrap()).await
    }

    pub async fn of(identity: impl Into<Arc<IdentityKey>>) -> Self {
        let identity = identity.into();
        let files = tempfile::tempdir().unwrap();
        let (relay, feed) = (
            Relay::start(0).await,
            StatusFeed::new(StatusSnapshot::default()),
        );
        let mut store = Store::open(&files.path().join("keeper.db")).unwrap();
        store
            .set_installation(&installation(identity.public_key()))
            .unwrap();
        let keeper = Keeper::with(&relay, identity, store, &feed).await;
        Self {
            files,
            relay,
            keeper,
        }
    }

    /// What is on the disk.
    pub fn store(&self) -> Store {
        Store::open(&self.files.path().join("keeper.db")).unwrap()
    }

    /// Shows a code. The relay lets everybody through from now on.
    pub async fn invite(&self) -> Invitation {
        let invitation = self.keeper.access.invite().unwrap();
        until("the window is open", || self.relay.is_window_open()).await;
        invitation
    }

    fn assert_nobody_is_pinned(&self) {
        let store = self.store();
        assert_eq!(store.phones().unwrap(), []);
        assert_eq!(store.paired_at().unwrap(), None);
        assert_eq!(store.link_generation().unwrap(), 0);
    }

    /// The whole of it.
    pub async fn pair(&self, number: u8) -> Phone {
        let invitation = self.invite().await;
        let mut phone = Phone::scan(number, invitation.code_text());
        let attempt = phone.ask_to_pair(&self.relay).await.unwrap();
        attempt.pending().await;
        invitation.claimed().await.unwrap();
        let (answered, accepted) = tokio::join!(invitation.answer(true), attempt.accepted());
        answered.unwrap();
        phone.accept(accepted).unwrap();
        phone
    }
}

async fn is_over(session: &sigla_channel::MuxSession) {
    timeout(Duration::from_secs(5), session.closed())
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_phone_and_keeper_pin_each_other() {
    let stage = Stage::new().await;
    let invitation = stage.invite().await;
    let mut phone = Phone::scan(PHONE, invitation.code_text());
    let attempt = phone.ask_to_pair(&stage.relay).await.unwrap();
    attempt.pending().await;
    let question = invitation.claimed().await.unwrap();
    assert_eq!(question.label, "iPhone");
    assert_eq!(question.verification_code, phone.verification_code());
    // Both only after the user has said yes.
    stage.assert_nobody_is_pinned();
    assert_eq!((stage.relay.link(), &phone.pinned), (0, &None));

    let (answered, accepted) = tokio::join!(invitation.answer(true), attempt.accepted());
    answered.unwrap();
    let agent = phone.accept(accepted).unwrap();
    assert_eq!(hex::encode(phone.pinned.unwrap()), stage.keeper.id);

    // The attestation, with the protocol crate and another Ed25519 than Keeper's
    // caller: `accept` has checked the signature.
    assert_eq!(agent.agent_address, [0xa1; 20]);
    assert_eq!(agent.master_address, [0xb2; 20]);
    assert_eq!(agent.network(), Network::Testnet);
    assert!(agent.issued_at_ms.abs_diff(now()) < 60_000);
    let day = 86_400_000;
    assert_eq!(agent.agent_valid_until_ms, agent.issued_at_ms + 90 * day);
    assert_eq!(agent.expires_at_ms, agent.issued_at_ms + 900_000);

    let store = stage.store();
    let [pinned] = &store.phones().unwrap()[..] else {
        panic!("not one phone");
    };
    assert_eq!(pinned.channel_key, Device::key(PHONE));
    assert_eq!(pinned.command_key, Phone::command_key(PHONE));
    assert!(store.paired_at().unwrap().is_some());
    assert_eq!(stage.relay.link(), 1);
    assert_eq!(store.link_generation().unwrap(), 1);
    until("the window is closed", || !stage.relay.is_window_open()).await;

    // From now on it is an ordinary device, also after Keeper has reconnected.
    attempt.session.close("done");
    for _ in 0..2 {
        let session = phone.device.connect(&stage.relay.url).await.unwrap();
        let stream = phone.device.follow(&session).await;
        assert_eq!(
            phone.device.catch_up(&stream).await.last(),
            Some(&Applied::Live)
        );
        stage.relay.cut_keeper();
        until("Keeper is back", || stage.relay.is_online()).await;
        assert_eq!(stage.relay.keepers_link(), Some(1));
    }
    let again = stage.keeper.access.invite();
    assert!(matches!(again, Err(NoInvitation::AlreadyPaired)));
}

/// The first of "The four cases": the relay offers a channel key that Keeper's
/// identity key has not signed.
#[tokio::test(flavor = "multi_thread")]
async fn a_relay_that_swaps_keepers_key_pairs_nobody() {
    let stage = Stage::new().await;
    let invitation = stage.invite().await;
    let forged = IdentityKey::ephemeral().unwrap();
    let forged = forged.certify_channel_key(&ChannelKeyCertificate {
        protocol_version: PROTOCOL_VERSION,
        channel_public_key: Device::key(66).to_vec(),
        issued_at_ms: now(),
        expires_at_ms: now() + 60_000,
    });
    stage.relay.hand_out(forged);
    let mut phone = Phone::scan(PHONE, invitation.code_text());
    let refused = phone.ask_to_pair(&stage.relay).await;
    assert!(matches!(refused, Err(ConnectError::WrongCertificate)));
    assert_eq!(phone.pinned, None);
    stage.assert_nobody_is_pinned();
}

/// The relay opens a channel of its own and puts its keys where those of the phone
/// belong. It has not seen the screen.
#[tokio::test(flavor = "multi_thread")]
async fn a_relay_that_swaps_the_phones_keys_pairs_nobody() {
    let stage = Stage::new().await;
    let invitation = stage.invite().await;
    let owner = Phone::scan(PHONE, invitation.code_text());
    let mut relay = Phone::scan(OTHER, invitation.code_text());

    // It has no secret.
    relay.invite.secret = vec![0; 32];
    let attempt = relay.ask_to_pair(&stage.relay).await.unwrap();
    assert_eq!(attempt.rejected().await, Reason::InvalidProof);

    // Even with a request of the owner that it cannot have, it gets nowhere: the
    // device key is another one, and no key in it can be changed.
    let genuine = owner.request();
    let mut swapped = genuine.clone();
    swapped.claims = relay.claims.encode_to_vec();
    for (request, reason) in [
        (genuine, Reason::InvalidClaims),
        (swapped, Reason::InvalidProof),
    ] {
        let session = relay.device.connect(&stage.relay.url).await.unwrap();
        let stream = ask(&session, PAIRING_STREAM, request.encode_to_vec()).await;
        let attempt = Attempt { session, stream };
        assert_eq!(attempt.rejected().await, reason);
    }
    stage.assert_nobody_is_pinned();
    // None of that has used up the code.
    let mut owner = owner;
    let attempt = owner.ask_to_pair(&stage.relay).await.unwrap();
    attempt.pending().await;
    invitation.claimed().await.unwrap();
}

/// The third and the fourth of "The four cases".
#[tokio::test(flavor = "multi_thread")]
async fn a_code_that_was_used_is_refused() {
    let stage = Stage::new().await;
    let invitation = stage.invite().await;
    let mut first = Phone::scan(PHONE, invitation.code_text());
    let mut second = Phone::scan(OTHER, invitation.code_text());
    let attempt = first.ask_to_pair(&stage.relay).await.unwrap();
    attempt.pending().await;

    // While the user compares.
    let late = second.ask_to_pair(&stage.relay).await.unwrap();
    assert_eq!(late.rejected().await, Reason::InviteUsed);
    let question = invitation.claimed().await.unwrap();
    assert_eq!(question.verification_code, first.verification_code());
    let (answered, _) = tokio::join!(invitation.answer(true), attempt.accepted());
    answered.unwrap();

    // Afterwards, already in the handshake.
    let refused = second.ask_to_pair(&stage.relay).await;
    assert!(refused.is_err());
    let phones = stage.store().phones().unwrap();
    assert_eq!(phones.len(), 1);
    assert_eq!(phones[0].channel_key, Device::key(PHONE));
}

/// On one thread, so that the test can turn the clock.
#[tokio::test]
async fn a_code_that_has_expired_is_refused() {
    let stage = Stage::new().await;
    let invitation = stage.invite().await;
    let mut phone = Phone::scan(PHONE, invitation.code_text());
    // It is in the channel in time, and asks too late.
    let session = phone.device.connect(&stage.relay.url).await.unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(300)).await;
    tokio::time::resume();
    assert!(matches!(invitation.claimed().await, Err(End::Expired)));
    drop(session);

    until("the window is closed", || !stage.relay.is_window_open()).await;
    until("Keeper is online", || stage.relay.is_online()).await;
    let refused = phone.ask_to_pair(&stage.relay).await;
    assert!(
        matches!(refused, Err(ConnectError::Refused)),
        "at the relay"
    );

    // A relay that lets it through all the same.
    let _other = stage.invite().await;
    let attempt = phone.ask_to_pair(&stage.relay).await.unwrap();
    assert_eq!(attempt.rejected().await, Reason::InvalidProof);
    stage.assert_nobody_is_pinned();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_no_of_the_user_ends_it() {
    let stage = Stage::new().await;
    let invitation = stage.invite().await;
    let mut phone = Phone::scan(PHONE, invitation.code_text());
    let attempt = phone.ask_to_pair(&stage.relay).await.unwrap();
    attempt.pending().await;
    invitation.claimed().await.unwrap();
    assert_eq!(invitation.answer(false).await, Err(End::Declined));
    // It arrives, although the window closes.
    assert_eq!(attempt.rejected().await, Reason::Declined);
    attempt.session.close("the test hangs up");
    until("the window is closed", || !stage.relay.is_window_open()).await;
    assert!(phone.ask_to_pair(&stage.relay).await.is_err());
    stage.assert_nobody_is_pinned();
}

/// The network changes in the middle, and the user has compared the numbers already.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_that_comes_back_goes_on() {
    let stage = Stage::new().await;
    let invitation = stage.invite().await;
    let mut phone = Phone::scan(PHONE, invitation.code_text());
    let first = phone.ask_to_pair(&stage.relay).await.unwrap();
    first.pending().await;
    let second = phone.ask_to_pair(&stage.relay).await.unwrap();
    second.pending().await;
    is_over(&first.session).await;
    invitation.claimed().await.unwrap();

    // It is gone when the user says yes. The relay does not want to at first, either.
    stage.relay.set_linking(Linking::Refused);
    stage.relay.cut_clients();
    is_over(&second.session).await;
    let answer = tokio::spawn(async move { invitation.answer(true).await });
    // The answer and the phone do not come in a certain order.
    let third = phone.ask_to_pair(&stage.relay).await.unwrap();
    let mut rejected = third.next().await.unwrap();

    if matches!(rejected, Answer::Pending(_)) {
        rejected = third.next().await.unwrap();
    }
    let Answer::Rejected(rejected) = rejected else {
        panic!("{rejected:?}");
    };
    assert_eq!(rejected.reason(), Reason::TemporaryFailure);
    stage.assert_nobody_is_pinned();

    stage.relay.set_linking(Linking::Works);
    let fourth = phone.ask_to_pair(&stage.relay).await.unwrap();
    // It is not asked again.
    let accepted = fourth.accepted().await;
    phone.accept(accepted).unwrap();
    assert_eq!(answer.await.unwrap(), Ok(()));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_answer_that_got_lost_is_given_again() {
    let stage = Stage::new().await;
    let mut phone = stage.pair(PHONE).await;
    phone.pinned = None;
    let attempt = phone.ask_to_pair(&stage.relay).await.unwrap();
    let accepted = attempt.accepted().await;
    phone.accept(accepted).unwrap();
    assert!(phone.pinned.is_some());

    phone.claims.device_label = "something else".into();
    let attempt = phone.ask_to_pair(&stage.relay).await.unwrap();
    assert_eq!(attempt.rejected().await, Reason::AlreadyPaired);
}

/// Somebody has a photograph of the code and an account of their own.
#[tokio::test(flavor = "multi_thread")]
async fn another_account_does_not_claim_the_code() {
    let stage = Stage::new().await;
    let invitation = stage.invite().await;
    let mut other = Phone::scan(OTHER, invitation.code_text());
    other.claims.master_address = vec![0xcc; 20];
    let attempt = other.ask_to_pair(&stage.relay).await.unwrap();
    assert_eq!(attempt.rejected().await, Reason::AccountMismatch);

    let mut phone = Phone::scan(PHONE, invitation.code_text());
    let attempt = phone.ask_to_pair(&stage.relay).await.unwrap();
    attempt.pending().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stranger_can_do_nothing_but_ask() {
    let stage = Stage::new().await;
    let invitation = stage.invite().await;
    let mut phone = Phone::scan(PHONE, invitation.code_text());
    let subscribe = StatusSubscribeRequest {
        protocol_version: PROTOCOL_VERSION,
        resume_from: None,
    };
    for metadata in [
        "sigla.keeper.status.v1",
        "sigla.keeper.local.pairing.v1",
        "something.else",
    ] {
        let session = phone.device.connect(&stage.relay.url).await.unwrap();
        let stream = ask(&session, metadata, subscribe.encode_to_vec()).await;
        assert!(stream.recv().await.is_err(), "{metadata}");
        is_over(&session).await;
    }
    // Nor while the user compares.
    let attempt = phone.ask_to_pair(&stage.relay).await.unwrap();
    attempt.pending().await;
    let _ = ask(&attempt.session, "sigla.keeper.status.v1", vec![]).await;
    is_over(&attempt.session).await;

    // The oldest have to make room, but not the one that has claimed the code.
    let holder = phone.ask_to_pair(&stage.relay).await.unwrap();
    holder.pending().await;
    let mut crowd = Vec::new();
    for number in 20..25 {
        let mut stranger = Device::new(number, &stage.keeper.id);
        crowd.push(stranger.connect(&stage.relay.url).await.unwrap());
    }
    is_over(&crowd[0]).await;
    is_over(&crowd[1]).await;
    invitation.claimed().await.unwrap();
    let (answered, _) = tokio::join!(invitation.answer(true), holder.accepted());
    answered.unwrap();
    // Being there at that moment has not let them in.
    for session in &crowd[2..] {
        let _ = ask(session, "sigla.keeper.status.v1", vec![]).await;
        is_over(session).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_new_code_replaces_the_one_before() {
    let stage = Stage::new().await;
    let first = stage.invite().await;
    let mut old = Phone::scan(PHONE, first.code_text());
    let attempt = old.ask_to_pair(&stage.relay).await.unwrap();
    attempt.pending().await;
    let second = stage.invite().await;
    assert_eq!(attempt.rejected().await, Reason::Declined);
    assert_eq!(first.answer(true).await, Err(End::Replaced));
    // It does not take the new one with it.
    drop(first);
    let mut phone = Phone::scan(OTHER, second.code_text());
    let attempt = phone.ask_to_pair(&stage.relay).await.unwrap();
    attempt.pending().await;
    let question = second.claimed().await.unwrap();
    assert_eq!(question.verification_code, phone.verification_code());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_is_removed_loses_its_channel() {
    let stage = Stage::new().await;
    let mut phone = stage.pair(PHONE).await;
    let session = phone.device.connect(&stage.relay.url).await.unwrap();
    let stream = phone.device.follow(&session).await;
    phone.device.catch_up(&stream).await;

    let access = stage.keeper.access.clone();
    let removed = access.remove_device(&Device::key(PHONE));
    assert!(removed.unwrap());
    is_over(&session).await;
    let refused = phone.device.connect(&stage.relay.url).await;
    assert!(matches!(refused, Err(ConnectError::Channel(_))));
    // Whoever can do that cannot pair a phone of their own.
    assert!(matches!(access.invite(), Err(NoInvitation::AlreadyPaired)));
    assert!(stage.store().paired_at().unwrap().is_some());
}

/// Keeps Keeper from writing to its disk until it is dropped.
fn block_disk(stage: &Stage) -> rusqlite::Connection {
    let connection = rusqlite::Connection::open(stage.files.path().join("keeper.db")).unwrap();
    connection.execute_batch("BEGIN IMMEDIATE").unwrap();
    connection
}

/// The connection to the relay is lost while the phone is written to a slow disk.
/// The one after it is made without the link.
#[tokio::test(flavor = "multi_thread")]
async fn a_link_that_is_stored_late_is_used() {
    let stage = Stage::new().await;
    let invitation = stage.invite().await;
    let mut phone = Phone::scan(PHONE, invitation.code_text());
    let attempt = phone.ask_to_pair(&stage.relay).await.unwrap();
    attempt.pending().await;
    let disk = block_disk(&stage);
    let answer = tokio::spawn(async move { invitation.answer(true).await });
    until("the relay has made the link", || stage.relay.link() == 1).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    stage.relay.cut_keeper();
    until("Keeper is back", || stage.relay.is_online()).await;
    assert_eq!(stage.relay.keepers_link(), Some(0));

    drop(disk);
    assert_eq!(answer.await.unwrap(), Ok(()));
    until("both agree on the link", || {
        stage.relay.is_online() && stage.relay.keepers_link() == Some(1)
    })
    .await;
    let attempt = phone.ask_to_pair(&stage.relay).await.unwrap();
    phone.accept(attempt.accepted().await).unwrap();
}

/// The user closes the window at the last moment, and the phone has just changed
/// networks. A no would make it forget a Keeper that has pinned it.
#[tokio::test(flavor = "multi_thread")]
async fn a_phone_that_is_being_pinned_never_hears_a_no() {
    let stage = Stage::new().await;
    let invitation = stage.invite().await;
    let mut phone = Phone::scan(PHONE, invitation.code_text());
    let first = phone.ask_to_pair(&stage.relay).await.unwrap();
    first.pending().await;
    let session = phone.device.connect(&stage.relay.url).await.unwrap();
    let disk = block_disk(&stage);
    let answer = tokio::spawn(async move { invitation.answer(true).await });
    until("the relay has made the link", || stage.relay.link() == 1).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    answer.abort();
    let _ = answer.await;

    let request = phone.request().encode_to_vec();
    let stream = ask(&session, PAIRING_STREAM, request).await;
    let second = Attempt { session, stream };
    let early = timeout(Duration::from_millis(200), second.next()).await;
    assert!(early.is_err(), "{early:?}");
    drop(disk);
    phone.accept(second.accepted().await).unwrap();
    assert_eq!(stage.store().phones().unwrap().len(), 1);
}

/// "If the link is revoked later".
#[tokio::test(flavor = "multi_thread")]
async fn a_paired_phone_makes_a_new_link() {
    let stage = Stage::new().await;
    let mut phone = stage.pair(PHONE).await;
    stage.relay.revoke_link();
    until("the window is open", || {
        stage.relay.keepers_link() == Some(0) && stage.relay.is_window_open()
    })
    .await;
    let mut stranger = Device::new(OTHER, &stage.keeper.id);
    let refused = stranger.connect(&stage.relay.url).await;
    assert!(matches!(refused, Err(ConnectError::Channel(_))));
    assert_eq!(stage.relay.link(), 0);

    let session = phone.device.connect(&stage.relay.url).await.unwrap();
    until("there is a link", || stage.relay.link() == 2).await;
    until("the window is closed", || !stage.relay.is_window_open()).await;
    assert_eq!(stage.store().link_generation().unwrap(), 2);
    let stream = phone.device.follow(&session).await;
    phone.device.catch_up(&stream).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn the_command_line_pairs_a_phone() {
    let stage = Stage::new().await;
    let path = stage.files.path().join("keeper.sock");
    let socket = Socket::bind(&path).unwrap();
    tokio::spawn(socket.serve(stage.keeper.desk.clone()));
    let code = |event| match event {
        Event::Opened(opened) => opened.code_text,
        other => panic!("{other:?}"),
    };
    let outcome = |event| match event {
        Event::Ended(ended) => ended.outcome(),
        other => panic!("{other:?}"),
    };

    // Whoever closes the window with the code withdraws it.
    let closed = Pairing::open(&path).await.unwrap();
    code(closed.next().await.unwrap());
    until("the window is open", || stage.relay.is_window_open()).await;
    drop(closed);
    until("the window is closed", || !stage.relay.is_window_open()).await;

    let replaced = Pairing::open(&path).await.unwrap();
    code(replaced.next().await.unwrap());
    let pairing = Pairing::open(&path).await.unwrap();
    let text = code(pairing.next().await.unwrap());
    let end = outcome(replaced.next().await.unwrap());
    assert_eq!(end, PairingOutcome::Replaced);

    until("the window is open", || stage.relay.is_window_open()).await;
    let mut phone = Phone::scan(PHONE, &text);
    let attempt = phone.ask_to_pair(&stage.relay).await.unwrap();
    attempt.pending().await;
    let Event::Claimed(claimed) = pairing.next().await.unwrap() else {
        panic!("not claimed");
    };
    assert_eq!(claimed.verification_code, phone.verification_code());
    pairing.answer(true).await.unwrap();
    phone.accept(attempt.accepted().await).unwrap();
    let end = outcome(pairing.next().await.unwrap());
    assert_eq!(end, PairingOutcome::Paired);

    let again = Pairing::open(&path).await.unwrap();
    let end = outcome(again.next().await.unwrap());
    assert_eq!(end, PairingOutcome::AlreadyPaired);
    local::read_status(&path).await.unwrap();

    // The log has neither the code nor the number.
    let log = stage.keeper.log.lock().unwrap().join("\n");
    assert!(log.contains("a phone was paired"), "{log}");
    let secret = &text["SIGLA-KEEPER-PAIR.".len()..];
    for hidden in [secret, &claimed.verification_code, &secret[60..100]] {
        assert!(!log.contains(hidden), "{log}");
    }
}
