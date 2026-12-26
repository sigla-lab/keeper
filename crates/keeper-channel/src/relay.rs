//! The connection to the relay, and the devices that come through it.

use std::collections::{BTreeSet, HashMap};
use std::fmt::Write as _;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use std::{convert::Infallible, io};

use keeper_agent_key::IdentityKey;
use keeper_engine::{DeviceKey, clock};
use keeper_protocol::PROTOCOL_VERSION;
use keeper_protocol::prost::Message as _;
use keeper_protocol::sigla::keeper::relay::v1::{
    IssueTicketRequest, IssueTicketResponse, KeeperHeartbeat, KeeperHello, KeeperToRelay,
    RelayToKeeper, TicketClaims, TicketRefusalReason, TicketRefused, issue_ticket_response,
    keeper_to_relay::Message as ToRelay, relay_to_keeper::Message as FromRelay,
};
use sigla_channel::{
    CarrierParts, DeviceAdmission, HandshakeError, MuxError, MuxSession, ResponderConfig,
    ResponderKeySelector,
};
use tokio::select;
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep, sleep_until, timeout};

use crate::carrier::{self, Carrier};
use crate::credentials::{Credentials, keeper_id};
use crate::feed::StatusFeed;
use crate::transport::{Lost, Socket, Transport};
use crate::{Report, session};

const TICKET_PATH: &str = "/v1/keeper/ticket";
const CONNECT_PATH: &str = "/v1/keeper/connect";

/// What the relay asks for has to be in this range.
const SHORTEST_HEARTBEAT: Duration = Duration::from_millis(100);
const LONGEST_HEARTBEAT: Duration = Duration::from_secs(15);
/// After so many heartbeats without a word, the relay is gone.
const SILENT_HEARTBEATS: u32 = 2;
const WELCOME_TIMEOUT: Duration = Duration::from_secs(10);

const SHORTEST_WAIT: Duration = Duration::from_secs(1);
const LONGEST_WAIT: Duration = Duration::from_secs(60);
const RENEWAL_CHECK: Duration = Duration::from_secs(60);

/// As many clients as the relay lets in.
const MAX_CARRIERS: usize = 32;
/// Messages of all devices together that wait for the connection.
const MAX_OUTGOING: usize = 256;

/// Lets devices reach this Keeper.
pub struct Service {
    transport: Transport,
    identity: IdentityKey,
    credentials: Arc<Credentials>,
    devices: Arc<BTreeSet<DeviceKey>>,
    feed: StatusFeed,
    link_generation: u64,
    log: Arc<Log>,
}

/// Why a connection to the relay ended.
enum End {
    Lost(Lost),
    /// The relay does not know the link any more.
    LinkRevoked,
}

impl From<Lost> for End {
    fn from(lost: Lost) -> Self {
        Self::Lost(lost)
    }
}

impl Service {
    /// `devices` are the ones that are let in. `link_generation` is what the relay
    /// called the link to the account of the user, or 0 if there is none.
    pub fn new(
        relay_url: &str,
        identity: IdentityKey,
        devices: impl IntoIterator<Item = DeviceKey>,
        link_generation: u64,
        feed: StatusFeed,
        report: Report,
    ) -> io::Result<Self> {
        let credentials = Credentials::new(&identity, clock::now()).map_err(io::Error::other)?;
        Ok(Self {
            transport: Transport::new(relay_url)?,
            identity,
            credentials: Arc::new(credentials),
            devices: Arc::new(devices.into_iter().collect()),
            feed,
            link_generation,
            log: Arc::new(Log {
                report,
                last: Mutex::default(),
            }),
        })
    }

    /// Connects to the relay, over and over. Never fails: Keeper trades without it.
    pub async fn run(mut self) -> Infallible {
        let mut wait = SHORTEST_WAIT;
        loop {
            let began = Instant::now();
            match self.connect().await {
                End::LinkRevoked if self.link_generation != 0 => {
                    let line = "the relay ended the link to the account; no phone gets through";
                    self.log.line(line);
                    // From now on as a Keeper that has none.
                    self.link_generation = 0;
                    continue;
                }
                End::LinkRevoked => self.log.line("the relay speaks of a link there never was"),
                End::Lost(Lost(reason)) => self.log.line(&reason),
            }
            if began.elapsed() >= LONGEST_WAIT {
                wait = SHORTEST_WAIT;
            }
            sleep(jittered(wait)).await;
            wait = (wait * 2).min(LONGEST_WAIT);
        }
    }

    async fn connect(&self) -> End {
        let connected = async {
            self.renew_credentials()?;
            let ticket = self.ticket().await?;
            let mut socket = self.transport.websocket(CONNECT_PATH, &ticket).await?;
            self.hello(&mut socket).await?;
            Ok(socket)
        };
        match connected.await {
            Ok(socket) => match self.serve(socket).await {
                Ok(never) => match never {},
                Err(end) => end,
            },
            Err(end) => end,
        }
    }

    fn renew_credentials(&self) -> Result<bool, Lost> {
        let renewed = self.credentials.renew(&self.identity, clock::now());
        renewed.map_err(|error| Lost::new("cannot make a channel key", error))
    }

    async fn ticket(&self) -> Result<String, End> {
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|error| Lost::new("cannot make a nonce", error))?;
        let claims = TicketClaims {
            protocol_version: PROTOCOL_VERSION,
            relay_host: self.transport.host().to_owned(),
            issued_at_ms: crate::status::time(clock::now()),
            nonce: nonce.to_vec(),
            link_generation: self.link_generation,
        };
        let request = IssueTicketRequest {
            protocol_version: PROTOCOL_VERSION,
            identity_public_key: self.identity.public_key().0.to_vec(),
            signed_claims: Some(self.identity.sign_ticket_claims(&claims)),
        };
        let answer = self.transport.post(TICKET_PATH, request.encode_to_vec());
        let answer = IssueTicketResponse::decode(answer.await?)
            .map_err(|error| Lost::new("cannot read the relay's answer", error))?;
        match answer.result {
            Some(issue_ticket_response::Result::Issued(issued)) => Ok(issued.ticket),
            Some(issue_ticket_response::Result::Refused(refused))
                if refused.reason() == TicketRefusalReason::LinkRevoked =>
            {
                Err(End::LinkRevoked)
            }
            Some(issue_ticket_response::Result::Refused(refused)) => {
                Err(Lost(refusal(&refused)).into())
            }
            None => Err(Lost("the relay gave an empty answer".into()).into()),
        }
    }

    async fn hello(&self, socket: &mut Socket) -> Result<(), Lost> {
        let hello = ToRelay::Hello(KeeperHello {
            channel_key_certificate: Some(self.credentials.certificate()),
        });
        send(socket, hello).await
    }

    /// Serves devices until the connection ends.
    async fn serve(&self, mut socket: Socket) -> Result<Infallible, End> {
        let welcome = timeout(WELCOME_TIMEOUT, receive(&mut socket)).await;
        let welcome = match welcome.map_err(|_| Lost("the relay says nothing".into()))?? {
            Some(FromRelay::Welcome(welcome)) => welcome,
            _ => return Err(Lost("the relay did not begin with a welcome".into()).into()),
        };
        let keeper = keeper_id(&self.identity);
        self.log
            .line(&format!("connected to the relay as {keeper}"));

        let every = Duration::from_millis(welcome.heartbeat_interval_ms.into())
            .clamp(SHORTEST_HEARTBEAT, LONGEST_HEARTBEAT);
        let mut heartbeat = interval(every);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut renewal = interval(RENEWAL_CHECK);
        let mut heard = Instant::now();
        let mut devices = Devices::new(self);
        loop {
            select! {
                message = receive(&mut socket) => {
                    heard = Instant::now();
                    match message? {
                        Some(FromRelay::LinkRevoked(revoked))
                            if revoked.generation == self.link_generation =>
                        {
                            return Err(End::LinkRevoked);
                        }
                        Some(message) => {
                            if let Some(answer) = devices.hear(message)? {
                                send(&mut socket, answer).await?;
                            }
                        }
                        // Something newer that may be ignored.
                        None => {}
                    }
                }
                Some(message) = devices.outgoing.recv() => {
                    if devices.may_send(&message) {
                        send(&mut socket, message).await?;
                    }
                }
                Some(_) = devices.sessions.join_next() => {}
                _ = heartbeat.tick() => {
                    let has_live_deployment = self.feed.is_trading();
                    let beat = ToRelay::Heartbeat(KeeperHeartbeat { has_live_deployment });
                    send(&mut socket, beat).await?;
                }
                _ = renewal.tick() => {
                    if self.renew_credentials()? {
                        self.hello(&mut socket).await?;
                    }
                }
                () = sleep_until(heard + every * SILENT_HEARTBEATS) => {
                    return Err(Lost("the relay went silent".into()).into());
                }
            }
        }
    }
}

/// The devices on one connection to the relay. When it ends, so do they.
struct Devices<'a> {
    service: &'a Service,
    carriers: HashMap<u64, Carrier>,
    /// Ids are never used again, so a lower one is a mistake.
    last_id: u64,
    sessions: JoinSet<()>,
    to_relay: Sender<ToRelay>,
    outgoing: Receiver<ToRelay>,
}

impl<'a> Devices<'a> {
    fn new(service: &'a Service) -> Self {
        let (to_relay, outgoing) = mpsc::channel(MAX_OUTGOING);
        Self {
            service,
            carriers: HashMap::new(),
            last_id: 0,
            sessions: JoinSet::new(),
            to_relay,
            outgoing,
        }
    }

    /// Takes in a message and gives what has to be answered at once.
    fn hear(&mut self, message: FromRelay) -> Result<Option<ToRelay>, Lost> {
        match message {
            FromRelay::CarrierOpened(opened) => {
                let id = opened.carrier_id;
                if id <= self.last_id {
                    return Err(Lost("the relay used the id of a device twice".into()));
                }
                self.last_id = id;
                if self.carriers.len() == MAX_CARRIERS {
                    self.service.log.line("too many devices at a time");
                    return Ok(Some(carrier::close(id)));
                }
                self.open(id)?;
            }
            FromRelay::Frame(frame) => {
                // One that is not there has just been closed.
                if let Some(carrier) = self.carriers.get(&frame.carrier_id)
                    && !carrier.deliver(frame.payload)
                {
                    self.carriers.remove(&frame.carrier_id);
                    return Ok(Some(carrier::close(frame.carrier_id)));
                }
            }
            FromRelay::CarrierClosed(closed) => {
                self.carriers.remove(&closed.carrier_id);
            }
            FromRelay::Welcome(_)
            | FromRelay::Heartbeat(_)
            | FromRelay::LinkEstablished(_)
            | FromRelay::LinkRefused(_)
            | FromRelay::LinkRevoked(_) => {}
        }
        Ok(None)
    }

    fn open(&mut self, id: u64) -> Result<(), Lost> {
        let opened = Carrier::open(id, self.to_relay.clone());
        let (carrier, parts) = opened.map_err(|error| Lost::new("cannot open a carrier", error))?;
        self.carriers.insert(id, carrier);
        let service = self.service;
        let config = responder(service.credentials.clone(), service.devices.clone());
        let (feed, log) = (service.feed.clone(), service.log.clone());
        let to_relay = self.to_relay.clone();
        self.sessions.spawn(async move {
            let end = attend(id, parts, config, &feed, &log).await;
            log.line(&format!("device connection {id} ended: {end}"));
            // After everything that the session has sent.
            let _ = to_relay.send(carrier::close(id)).await;
        });
        Ok(())
    }

    /// Whether the relay still knows the carrier that this is about.
    fn may_send(&mut self, message: &ToRelay) -> bool {
        match message {
            ToRelay::Frame(frame) => self.carriers.contains_key(&frame.carrier_id),
            ToRelay::CloseCarrier(close) => self.carriers.remove(&close.carrier_id).is_some(),
            _ => true,
        }
    }
}

fn responder(credentials: Arc<Credentials>, devices: Arc<BTreeSet<DeviceKey>>) -> ResponderConfig {
    ResponderConfig::new(
        ResponderKeySelector::Select(Box::new(move |chosen| credentials.select(chosen))),
        Box::new(move |device| {
            if devices.contains(device) {
                DeviceAdmission::Trusted
            } else {
                DeviceAdmission::Reject
            }
        }),
    )
}

/// Lets a device in, serves it, and tells how that ended.
async fn attend(
    id: u64,
    carrier: CarrierParts,
    config: ResponderConfig,
    feed: &StatusFeed,
    log: &Log,
) -> String {
    let accepted = MuxSession::accept_responder(carrier, config, session::options()).await;
    let session = match accepted {
        Ok(session) => session,
        Err(MuxError::Transport(HandshakeError::DeviceRejected)) => {
            return "the device is not paired with this Keeper".into();
        }
        Err(MuxError::Transport(HandshakeError::ChannelKeyRefresh(_))) => {
            return "the device used an earlier channel key and got the current one".into();
        }
        Err(error) => return error.to_string(),
    };
    // Until then, it may be somebody who repeats what the device once sent.
    if let Err(error) = session.authenticated().await {
        return error.to_string();
    }
    if let Some(device) = session.peer_device() {
        // The middle of the key: every one begins with the same byte.
        let short = hex::encode(&device.public_key[1..5]);
        log.line(&format!("device {short} is on connection {id}"));
    }
    session::serve(&session, feed).await.to_string()
}

async fn send(socket: &mut Socket, message: ToRelay) -> Result<(), Lost> {
    let envelope = KeeperToRelay {
        protocol_version: PROTOCOL_VERSION,
        message: Some(message),
    };
    socket.send(envelope.encode_to_vec()).await
}

/// `None` for a message this version does not know. Can be dropped without losing
/// one.
async fn receive(socket: &mut Socket) -> Result<Option<FromRelay>, Lost> {
    let envelope = RelayToKeeper::decode(socket.next().await?)
        .map_err(|error| Lost::new("cannot read what the relay says", error))?;
    if envelope.protocol_version != PROTOCOL_VERSION {
        let version = envelope.protocol_version;
        return Err(Lost(format!("the relay speaks version {version}")));
    }
    Ok(envelope.message)
}

fn refusal(refused: &TicketRefused) -> String {
    let mut text = String::from("the relay gave no ticket: ");
    match refused.reason() {
        TicketRefusalReason::UnsupportedVersion => {
            let (min, max) = (refused.min_protocol_version, refused.max_protocol_version);
            let _ = write!(
                text,
                "it speaks versions {min} to {max} and this Keeper {PROTOCOL_VERSION}; \
                 one of them needs an update"
            );
        }
        TicketRefusalReason::ClockSkew => {
            let ahead = crate::status::time(clock::now()).saturating_sub(refused.relay_time_ms);
            let _ = write!(
                text,
                "the clock of this machine is {ahead} ms ahead of the relay's"
            );
        }
        TicketRefusalReason::Invalid => text += "it does not accept the request",
        TicketRefusalReason::LinkRevoked => text += "the link was revoked",
        TicketRefusalReason::Unspecified => text += "it gave no reason that is known",
    }
    text
}

/// Between half of it and all of it, so that not all Keepers come back at the same
/// moment.
fn jittered(wait: Duration) -> Duration {
    let random = getrandom::u32().unwrap_or(u32::MAX) % 512;
    wait / 2 + wait * random / 1_024
}

/// The lines for the log. One that says the same as the line before is left out.
struct Log {
    report: Report,
    last: Mutex<String>,
}

impl Log {
    fn line(&self, line: &str) {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if *last != line {
            line.clone_into(&mut last);
            (self.report)(line);
        }
    }
}
