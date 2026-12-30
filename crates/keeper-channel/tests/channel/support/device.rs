//! A phone, as far as the channel and the status go. It knows Keeper only by the
//! identity key it has pinned, and follows `protocol/status.md`.

use ed25519_dalek::{Signature, VerifyingKey};
use futures_util::{SinkExt, StreamExt};
use keeper_protocol::prost::Message as _;
use keeper_protocol::sigla::keeper::identity::v1::{
    ChannelKeyCertificate, SignedChannelKeyCertificate,
};
use keeper_protocol::sigla::keeper::relay::v1::{
    ClientFrame, ClientToRelay, RelayToClient, client_to_relay, relay_to_client,
};
use keeper_protocol::sigla::keeper::status::v1::{
    StatusChange, StatusCursor, StatusSnapshot, StatusSubscribeRequest, StatusUpdate,
    status_change::Change, status_update::Update,
};
use keeper_protocol::{PROTOCOL_VERSION, context, signing_input};
use sigla_channel::{
    AwsLcDeviceSigner, DeviceSigner, EnvironmentKey, HandshakeError, InitiatorConfig, MuxError,
    MuxSession, MuxStream, SessionOptions, StreamOptions, StreamPriority, memory_carrier_pair,
};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;

use super::relay::{ACCOUNT, now};

pub struct Device {
    scalar: [u8; 32],
    pub keeper_id: String,
    pub status: Option<StatusSnapshot>,
    pub cursor: Option<StatusCursor>,
    /// Certificates that Keeper sent in place of one with an earlier key.
    pub replacements: usize,
}

#[derive(Debug)]
pub enum ConnectError {
    /// The relay did not let it through.
    Refused,
    /// The channel key is not that of this Keeper.
    WrongCertificate,
    Channel(MuxError),
}

/// What the device did with an update.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Applied {
    Snapshot,
    Delta,
    Live,
    Refused,
    /// It does not fit. The device has to subscribe again without a cursor.
    Unusable,
}

impl Device {
    pub fn new(number: u8, keeper_id: &str) -> Self {
        Self {
            scalar: [number; 32],
            keeper_id: keeper_id.to_owned(),
            status: None,
            cursor: None,
            replacements: 0,
        }
    }

    /// What Keeper pins.
    pub fn key(number: u8) -> [u8; 65] {
        AwsLcDeviceSigner::from_scalar(&[number; 32])
            .unwrap()
            .public_key()
    }

    pub async fn connect(&mut self, relay_url: &str) -> Result<MuxSession, ConnectError> {
        let mut replacement = None;
        loop {
            match self.try_to_connect(relay_url, replacement.take()).await {
                // Only once.
                Err(ConnectError::Channel(MuxError::Transport(
                    HandshakeError::ChannelKeyRefresh(certificate),
                ))) if self.replacements == 0 => {
                    self.replacements += 1;
                    let certificate = SignedChannelKeyCertificate::decode(&*certificate).unwrap();
                    replacement = Some(certificate);
                }
                result => return result,
            }
        }
    }

    async fn try_to_connect(
        &self,
        relay_url: &str,
        replacement: Option<SignedChannelKeyCertificate>,
    ) -> Result<MuxSession, ConnectError> {
        let url = relay_url.replace("http", "ws");
        let url = format!("{url}/v1/keepers/{}/connect", self.keeper_id);
        let mut request = url.into_client_request().unwrap();
        let bearer = format!("Bearer {ACCOUNT}").parse().unwrap();
        request.headers_mut().insert("authorization", bearer);
        let (mut socket, _) = connect_async(request).await.unwrap();
        let certificate = loop {
            let Some(Ok(Message::Binary(bytes))) = socket.next().await else {
                return Err(ConnectError::Refused);
            };
            match RelayToClient::decode(bytes).unwrap().message.unwrap() {
                relay_to_client::Message::KeeperStatus(status) => {
                    if let Some(certificate) = status.channel_key_certificate {
                        break certificate;
                    }
                }
                relay_to_client::Message::Refused(_) => return Err(ConnectError::Refused),
                other => panic!("unexpected: {other:?}"),
            }
        };
        let certificate = replacement.unwrap_or(certificate);
        let public_key = self
            .check(&certificate)
            .ok_or(ConnectError::WrongCertificate)?;

        let (channel, mut carrier) = memory_carrier_pair(65_536);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    frame = carrier.receiver.recv() => {
                        let Ok(payload) = frame else { return };
                        let envelope = ClientToRelay {
                            protocol_version: PROTOCOL_VERSION,
                            message: Some(client_to_relay::Message::Frame(ClientFrame { payload })),
                        };
                        let message = Message::binary(envelope.encode_to_vec());
                        if socket.send(message).await.is_err() {
                            return carrier.closer.close("the relay is gone");
                        }
                    }
                    message = socket.next() => {
                        let Some(Ok(Message::Binary(bytes))) = message else {
                            return carrier.closer.close("the relay hung up");
                        };
                        let message = RelayToClient::decode(bytes).unwrap().message;
                        if let Some(relay_to_client::Message::Frame(frame)) = message
                            && carrier.sender.send(frame.payload).await.is_err()
                        {
                            return;
                        }
                    }
                }
            }
        });

        let environment_id = format!("sigla-keeper/{}", self.keeper_id);
        let mut config = InitiatorConfig::new(
            EnvironmentKey {
                environment_id,
                public_key,
            },
            AwsLcDeviceSigner::from_scalar(&self.scalar).unwrap(),
        );
        config.request_certificate_refresh = true;
        MuxSession::open_initiator(channel, config, SessionOptions::default())
            .await
            .map_err(ConnectError::Channel)
    }

    /// Step 3.2 of `protocol/pairing.md`. Gives the channel key.
    fn check(&self, signed: &SignedChannelKeyCertificate) -> Option<[u8; 65]> {
        let identity: [u8; 32] = hex::decode(&self.keeper_id).unwrap().try_into().unwrap();
        let identity = VerifyingKey::from_bytes(&identity).unwrap();
        let signature = Signature::from_slice(&signed.signature).unwrap();
        let input = signing_input(context::CHANNEL_KEY, &signed.certificate);
        identity.verify_strict(&input, &signature).ok()?;
        let certificate = ChannelKeyCertificate::decode(&*signed.certificate).unwrap();
        assert_eq!(certificate.protocol_version, PROTOCOL_VERSION);
        let (from, until) = (certificate.issued_at_ms, certificate.expires_at_ms);
        assert!(from <= now() + 300_000 && now() < until);
        assert!(until - from <= 7 * 24 * 60 * 60 * 1_000);
        certificate.channel_public_key.try_into().ok()
    }

    /// Goes on from where it was.
    pub async fn follow(&self, session: &MuxSession) -> MuxStream {
        let request = StatusSubscribeRequest {
            protocol_version: PROTOCOL_VERSION,
            resume_from: self.cursor,
        };
        ask(session, "sigla.keeper.status.v1", request.encode_to_vec()).await
    }

    /// Takes updates until the status is live, and tells what they were.
    pub async fn catch_up(&mut self, stream: &MuxStream) -> Vec<Applied> {
        let mut all = Vec::new();
        while all.last() != Some(&Applied::Live) {
            all.push(self.take_update(stream).await.unwrap());
        }
        all
    }

    pub async fn take_update(&mut self, stream: &MuxStream) -> Result<Applied, MuxError> {
        let bytes = stream.recv().await?.expect("Keeper closed the stream");
        Ok(self.apply(StatusUpdate::decode(&*bytes).unwrap()))
    }

    /// "Applying updates" in `protocol/status.md`.
    pub fn apply(&mut self, update: StatusUpdate) -> Applied {
        assert_eq!(update.protocol_version, PROTOCOL_VERSION);
        let applied = match update.update.unwrap() {
            Update::Snapshot(snapshot) => {
                self.status = Some(snapshot);
                Applied::Snapshot
            }
            Update::Delta(delta) => {
                let next = self.cursor.map(|cursor| StatusCursor {
                    sequence: cursor.sequence + 1,
                    ..cursor
                });
                let Some(status) = self.status.as_mut().filter(|_| next == update.cursor) else {
                    return Applied::Unusable;
                };
                status.taken_at_ms = delta.changed_at_ms;
                for change in delta.changes {
                    apply_change(status, change);
                }
                Applied::Delta
            }
            Update::Live(_) if self.cursor == update.cursor => Applied::Live,
            Update::Live(_) => return Applied::Unusable,
            Update::Refused(_) => return Applied::Refused,
        };
        self.cursor = update.cursor;
        applied
    }
}

/// Opens a stream with one message on it.
pub async fn ask(session: &MuxSession, metadata: &str, request: Vec<u8>) -> MuxStream {
    let options = StreamOptions::new(StreamPriority::Metadata);
    let options = options.with_metadata(metadata.as_bytes().to_vec());
    let stream = session.open_stream(&options).unwrap();
    let _ = stream.send(request).await;
    stream
}

fn apply_change(status: &mut StatusSnapshot, change: StatusChange) {
    fn put<T>(items: &mut Vec<T>, item: T, is_same: impl Fn(&T) -> bool) {
        match items.iter_mut().find(|old| is_same(old)) {
            Some(old) => *old = item,
            None => items.push(item),
        }
    }
    match change.change.unwrap() {
        Change::KillSwitch(new) => status.kill_switch = Some(new),
        Change::Deployment(new) => {
            let id = new.deployment_id.clone();
            put(&mut status.deployments, *new, |old| old.deployment_id == id);
        }
        Change::Ledger(new) => {
            let id = new.deployment_id.clone();
            put(&mut status.ledgers, new, |old| old.deployment_id == id);
        }
        Change::StrategyPackage(new) => {
            let version = new.strategy.clone();
            put(&mut status.strategy_packages, new, |old| {
                old.strategy == version
            });
        }
        Change::RemovedDeploymentId(id) => {
            status.deployments.retain(|old| old.deployment_id != id);
            status.ledgers.retain(|old| old.deployment_id != id);
        }
        Change::RemovedStrategy(version) => {
            let packages = &mut status.strategy_packages;
            packages.retain(|old| old.strategy.as_ref() != Some(&version));
        }
    }
}
