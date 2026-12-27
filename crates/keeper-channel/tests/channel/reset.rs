//! "Reset" in `protocol/pairing.md`: what is left afterwards, and what happens if it
//! is interrupted.

use std::cell::RefCell;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use keeper_agent_key::{IdentityKey, KeyError, PublicKey};
use keeper_channel::local::{self, Socket};
use keeper_channel::{Keys, Obey, ResetError, StatusFeed, reset};
use keeper_engine::{DeviceKey, Engine, ResetStage, Store};
use keeper_protocol::sigla::keeper::status::v1::StatusSnapshot;
use tokio::time::timeout;

use crate::pairing::Stage;
use crate::support::device::ConnectError;
use crate::support::trading::{ID, Trading};
use crate::support::{Keeper, until};

const PHONE: u8 = 7;

/// Keys that are nowhere but here.
struct Memory {
    identity: Mutex<Option<Arc<IdentityKey>>>,
    /// Destroying them fails so many times.
    failures: Mutex<u32>,
}

impl Memory {
    fn new() -> (Self, Arc<IdentityKey>) {
        let identity = Arc::new(IdentityKey::ephemeral().unwrap());
        let keys = Self {
            identity: Mutex::new(Some(identity.clone())),
            failures: Mutex::new(0),
        };
        (keys, identity)
    }
}

impl Keys for Memory {
    fn open_identity(&self, public_key: PublicKey) -> Result<Arc<IdentityKey>, KeyError> {
        let identity = self.identity.lock().unwrap().clone();
        identity.ok_or_else(|| KeyError::NotFound(public_key.to_string()))
    }

    fn destroy_all(&self) -> Result<(), KeyError> {
        let mut failures = self.failures.lock().unwrap();
        if *failures > 0 {
            *failures -= 1;
            return Err(KeyError::NotDeleted);
        }
        *self.identity.lock().unwrap() = None;
        Ok(())
    }
}

/// Everything about money that is on the disk.
fn books(stage: &Stage) -> (String, i64, i64) {
    let path = stage.files.path().join("keeper.db");
    let connection = rusqlite::Connection::open(path).unwrap();
    let read = |sql: &str| connection.query_row(sql, [], |row| row.get(0)).unwrap();
    let ledger = connection
        .query_row("SELECT ledger FROM ledgers", [], |row| row.get(0))
        .unwrap();
    let (writes, events) = ("SELECT count(*) FROM writes", "SELECT count(*) FROM events");
    (ledger, read(writes), read(events))
}

fn assert_still_paired(store: &Store) {
    assert!(store.paired_at().unwrap().is_some());
    assert!(store.installation().unwrap().is_some());
    assert_eq!(store.devices().unwrap().len(), 1);
}

fn assert_reset(store: &Store) {
    assert_eq!(store.reset_stage().unwrap(), None);
    assert_eq!(store.installation().unwrap(), None);
    assert_eq!(store.paired_at().unwrap(), None);
    assert_eq!(store.devices().unwrap(), Vec::<DeviceKey>::new());
    assert_eq!(store.phones().unwrap(), []);
    assert_eq!(store.link_generation().unwrap(), 0);
}

/// A paired Keeper that has traded is reset. `identity` is what somebody has copied.
async fn leaves_only_the_books(keys: &impl Keys, identity: Arc<IdentityKey>) {
    let mut stage = Stage::of(identity.clone()).await;
    let mut phone = stage.pair(PHONE).await;
    let mut trading = Trading::on(stage.store());
    trading.minute();
    drop(trading);
    let account = stage.store().former_account().unwrap();
    let before = books(&stage);
    assert!(before.1 > 0 && before.2 > 0);
    let link = stage.relay.link();
    assert_ne!(link, 0);
    // Whoever restores this has the old link.
    let copy = tempfile::tempdir().unwrap();
    let copied = copy.path().join("keeper.db");
    let source = rusqlite::Connection::open(stage.files.path().join("keeper.db")).unwrap();
    let into = format!("VACUUM INTO '{}'", copied.display());
    source.execute_batch(&into).unwrap();
    drop(source);

    stage.keeper.stop();
    let mut store = stage.store();
    reset(&stage.relay.url, keys, &mut store, async {}, &|_| {})
        .await
        .unwrap();
    assert_reset(&store);
    assert_eq!(store.former_account().unwrap(), account);
    assert_eq!(books(&stage), before);
    // Nobody approves of the deployment any more, so nothing goes on with it.
    let engine = Engine::open(store).unwrap();
    assert!(engine.not_loaded().unwrap().is_empty());
    assert!(!engine.store().log(ID, 0).unwrap().is_empty());
    let gone = keys.open_identity(identity.public_key());
    assert!(matches!(gone, Err(KeyError::NotFound(_))));

    // The old generation is over, for the phone and for a copy of the Keeper.
    assert_eq!(stage.relay.link(), 0);
    let refused = phone.device.connect(&stage.relay.url).await;
    assert!(matches!(refused, Err(ConnectError::Refused)));
    let copied = Store::open(&copied).unwrap();
    assert_eq!(copied.link_generation().unwrap(), link);
    let feed = StatusFeed::new(StatusSnapshot::default());
    let obey: Obey = Arc::new(|_| Box::pin(async { None }));
    let old = Keeper::spawn(&stage.relay, identity, copied, &feed, obey);
    until("the relay refuses the old link", || {
        old.has_said("the relay ended the link")
    })
    .await;
    until("it is back without one", || stage.relay.is_online()).await;
    assert_eq!(stage.relay.keepers_link(), Some(0));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reset_leaves_only_the_books() {
    let (keys, identity) = Memory::new();
    leaves_only_the_books(&keys, identity).await;
}

/// With keys in the keychain of whoever runs this, under a name that only this test
/// uses.
#[cfg(target_os = "macos")]
#[tokio::test(flavor = "multi_thread")]
async fn a_reset_leaves_no_key_in_the_keychain() {
    use keeper_agent_key::AgentKeyStore;
    use keeper_hyperliquid::Network;

    struct Mine(AgentKeyStore);
    impl Drop for Mine {
        fn drop(&mut self) {
            let _ = self.0.destroy_all();
        }
    }

    let service = format!("pro.sigla.keeperd.test.reset.{}", std::process::id());
    let keys = Mine(AgentKeyStore::with_service(&service).unwrap());
    let agent = keys.0.create().unwrap();
    let identity = Arc::new(keys.0.create_identity().unwrap());
    assert!(keys.0.open(agent, Network::Testnet).is_ok());
    leaves_only_the_books(&keys.0, identity).await;
    let gone = keys.0.open(agent, Network::Testnet);
    assert!(matches!(gone, Err(KeyError::NotFound(_))));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reset_that_is_interrupted_can_only_be_finished() {
    let (keys, identity) = Memory::new();
    let mut stage = Stage::of(identity).await;
    stage.pair(PHONE).await;
    stage.keeper.stop();
    let url = &stage.relay.url;

    // It ends while the relay is asked.
    stage.relay.mute(true);
    let mut store = stage.store();
    // The last moment at which orders can be cancelled: how far the reset was then, and
    // whether there was a key.
    let withdrawn = RefCell::new(Vec::new());
    let withdraw = async || {
        let stage = stage.store().reset_stage().unwrap().unwrap();
        let has_key = keys.identity.lock().unwrap().is_some();
        withdrawn.borrow_mut().push((stage, has_key));
    };
    let asked = reset(url, &keys, &mut store, withdraw(), &|_| {});
    let ended = timeout(Duration::from_millis(500), asked).await;
    assert!(ended.is_err());
    let mut store = stage.store();
    assert_eq!(store.reset_stage().unwrap(), Some(ResetStage::Begun));
    assert_still_paired(&store);

    // The relay ends the link, and then the keys cannot be destroyed.
    stage.relay.mute(false);
    *keys.failures.lock().unwrap() = 2;
    let failed = reset(url, &keys, &mut store, withdraw(), &|_| {}).await;
    assert!(matches!(failed, Err(ResetError::Keys(_))), "{failed:?}");
    let mut store = stage.store();
    assert_eq!(store.reset_stage().unwrap(), Some(ResetStage::Unlinked));
    assert_still_paired(&store);

    // The same again, now that the link is dealt with.
    let failed = reset(url, &keys, &mut store, withdraw(), &|_| {}).await;
    assert!(matches!(failed, Err(ResetError::Keys(_))), "{failed:?}");

    // It ends right after the keys are gone. The relay is not asked again, because
    // nobody could.
    keys.destroy_all().unwrap();
    let tickets = stage.relay.tickets().len();
    let done = reset(url, &keys, &mut store, withdraw(), &|_| {});
    done.await.unwrap();
    let expected = [
        (ResetStage::Begun, true),
        (ResetStage::Begun, true),
        (ResetStage::Unlinked, true),
        (ResetStage::Unlinked, false),
    ];
    assert_eq!(*withdrawn.borrow(), expected);
    assert_reset(&store);
    assert_eq!(stage.relay.tickets().len(), tickets);
}

/// The relay has ended the link, and Keeper did not hear of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_link_that_is_over_does_not_hold_up_a_reset() {
    let (keys, identity) = Memory::new();
    let mut stage = Stage::of(identity).await;
    stage.pair(PHONE).await;
    stage.keeper.stop();
    stage.relay.revoke_link();
    let lines: Mutex<Vec<String>> = Mutex::default();
    let report = |line: &str| lines.lock().unwrap().push(line.to_owned());
    let mut store = stage.store();
    let done = reset(&stage.relay.url, &keys, &mut store, async {}, &report);
    timeout(Duration::from_secs(10), done)
        .await
        .unwrap()
        .unwrap();
    assert_reset(&store);
    assert!(lines.lock().unwrap()[0].contains("has ended the link"));
}

/// Whoever controls the relay cannot prevent a reset.
#[tokio::test]
async fn a_reset_works_without_the_relay() {
    let (keys, identity) = Memory::new();
    let mut stage = Stage::of(identity).await;
    stage.pair(PHONE).await;
    stage.keeper.stop();
    let mut store = stage.store();
    let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", closed.local_addr().unwrap());
    drop(closed);
    // It tries for a while.
    tokio::time::pause();
    reset(&url, &keys, &mut store, async {}, &|_| {})
        .await
        .unwrap();
    assert_reset(&store);
}

#[tokio::test(flavor = "multi_thread")]
async fn the_program_that_runs_ends_for_a_reset() {
    let (_, identity) = Memory::new();
    let stage = Stage::of(identity).await;
    stage.pair(PHONE).await;
    let path = stage.files.path().join("keeper.sock");
    let socket = Socket::bind(&path).unwrap();
    let serving = tokio::spawn(socket.serve(stage.keeper.desk.clone()));
    local::read_status(&path).await.unwrap();
    assert!(!serving.is_finished());
    local::begin_reset(&path).await.unwrap();
    timeout(Duration::from_secs(5), serving)
        .await
        .unwrap()
        .unwrap();
    let store = stage.store();
    assert_eq!(store.reset_stage().unwrap(), Some(ResetStage::Begun));
    assert_still_paired(&store);
}
