//! What the tests need around Keeper: a relay, a device and a deployment.

pub mod device;
pub mod phone;
pub mod relay;
pub mod trading;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use keeper_agent_key::{IdentityKey, PublicKey};
use keeper_channel::{Access, Service, StatusFeed};
use keeper_engine::{DeviceKey, Installation, Store};
use keeper_hyperliquid::{HexBytes, Network};
use keeper_protocol::PROTOCOL_VERSION;
use keeper_protocol::sigla::keeper::identity::v1::{
    ChannelKeyCertificate, SignedChannelKeyCertificate,
};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep};

use device::Device;
use relay::Relay;

/// A Keeper that is connected to the relay. Stops when it is dropped.
pub struct Keeper {
    pub id: String,
    pub log: Arc<Mutex<Vec<String>>>,
    /// Valid, and for a channel key that Keeper no longer has.
    pub earlier_certificate: SignedChannelKeyCertificate,
    pub access: Access,
    task: JoinHandle<()>,
}

/// Whom the Keeper in the tests trades for.
pub fn installation(identity: PublicKey) -> Installation {
    Installation {
        network: Network::Testnet,
        account: HexBytes([0xb2; 20]),
        agent: HexBytes([0xa1; 20]),
        identity,
    }
}

impl Keeper {
    /// With devices that were paired some other way.
    pub async fn start(
        relay: &Relay,
        devices: &[DeviceKey],
        link_generation: u64,
        feed: &StatusFeed,
    ) -> Self {
        let identity = IdentityKey::ephemeral().unwrap();
        let mut store = Store::in_memory().unwrap();
        store
            .set_installation(&installation(identity.public_key()))
            .unwrap();
        for device in devices {
            store.pin_device(1, device).unwrap();
        }
        store.set_link_generation(1, link_generation).unwrap();
        Self::with(relay, identity, store, feed).await
    }

    pub async fn with(
        relay: &Relay,
        identity: IdentityKey,
        store: Store,
        feed: &StatusFeed,
    ) -> Self {
        let id = hex::encode(identity.public_key().0);
        let earlier_certificate = identity.certify_channel_key(&ChannelKeyCertificate {
            protocol_version: PROTOCOL_VERSION,
            channel_public_key: Device::key(200).to_vec(),
            issued_at_ms: relay::now(),
            expires_at_ms: relay::now() + 60_000,
        });
        let log: Arc<Mutex<Vec<String>>> = Arc::default();
        let lines = log.clone();
        let report = Box::new(move |line: &str| lines.lock().unwrap().push(line.to_owned()));
        let service = Service::new(&relay.url, identity, store, feed.clone(), report);
        let service = service.unwrap();
        let access = service.access();
        let task = tokio::spawn(async move { match service.run().await {} });
        until("Keeper is online", || relay.is_online()).await;
        Self {
            id,
            log,
            earlier_certificate,
            access,
            task,
        }
    }

    pub fn has_said(&self, part: &str) -> bool {
        let log = self.log.lock().unwrap();
        log.iter().any(|line| line.contains(part))
    }
}

impl Drop for Keeper {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub async fn until(what: &str, is_so: impl Fn() -> bool) {
    let began = Instant::now();
    while !is_so() {
        assert!(began.elapsed() < Duration::from_secs(10), "never: {what}");
        sleep(Duration::from_millis(5)).await;
    }
}
