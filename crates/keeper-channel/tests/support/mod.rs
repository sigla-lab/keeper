//! What the tests need around Keeper: a relay, a device and a deployment.

pub mod device;
pub mod relay;
pub mod trading;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use keeper_agent_key::IdentityKey;
use keeper_channel::{Service, StatusFeed};
use keeper_engine::DeviceKey;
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
    task: JoinHandle<()>,
}

impl Keeper {
    pub async fn start(
        relay: &Relay,
        devices: &[DeviceKey],
        link_generation: u64,
        feed: &StatusFeed,
    ) -> Self {
        let identity = IdentityKey::ephemeral().unwrap();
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
        let service = Service::new(
            &relay.url,
            identity,
            devices.iter().copied(),
            link_generation,
            feed.clone(),
            report,
        );
        let service = service.unwrap();
        let task = tokio::spawn(async move { match service.run().await {} });
        until("Keeper is online", || relay.is_online()).await;
        Self {
            id,
            log,
            earlier_certificate,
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
