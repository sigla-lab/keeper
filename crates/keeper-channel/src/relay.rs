//! The connection to the relay, and the devices that come through it.

use std::collections::HashMap;
use std::fmt::Write as _;
use std::future::pending;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use std::{convert::Infallible, io};

use keeper_agent_key::IdentityKey;
use keeper_engine::{Store, clock};
use keeper_protocol::PROTOCOL_VERSION;
use keeper_protocol::prost::Message as _;
use keeper_protocol::sigla::keeper::relay::v1::{
    ClosePairing, EstablishLink, IssueTicketRequest, IssueTicketResponse, KeeperHeartbeat,
    KeeperHello, KeeperToRelay, OpenPairing, RelayToKeeper, TicketClaims, TicketRefusalReason,
    TicketRefused, issue_ticket_response, keeper_to_relay::Message as ToRelay,
    relay_to_keeper::Message as FromRelay,
};
use sigla_channel::{
    CarrierParts, HandshakeError, MuxError, MuxSession, PeerAdmission, ResponderConfig,
    ResponderKeySelector,
};
use tokio::select;
use tokio::sync::mpsc::{self, Receiver, Sender};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior, interval, sleep, sleep_until, timeout};

use crate::access::Access;
use crate::carrier::{self, Carrier};
use crate::credentials::{Credentials, keeper_id};
use crate::feed::StatusFeed;
use crate::session::{self, Peer};
use crate::transport::{Lost, Socket, Transport};
use crate::{Report, pairing};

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

/// How long the relay lets devices through that have no link, unless it is asked
/// again. It allows no more.
const WINDOW: Duration = Duration::from_secs(10 * 60);
/// How long the relay has to make a link.
const LINK_TIMEOUT: Duration = Duration::from_secs(10);

/// As many clients as the relay lets in.
const MAX_CARRIERS: usize = 32;
/// Messages of all devices together that wait for the connection.
const MAX_OUTGOING: usize = 256;

/// Lets devices reach this Keeper.
pub struct Service {
    transport: Transport,
    identity: Arc<IdentityKey>,
    credentials: Arc<Credentials>,
    access: Access,
    feed: StatusFeed,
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
    /// `store` says which devices are let in, and keeps those that are paired. It may
    /// be another one on the same file as that of the engine.
    pub fn new(
        relay_url: &str,
        identity: IdentityKey,
        store: Store,
        feed: StatusFeed,
        report: Report,
    ) -> io::Result<Self> {
        let credentials = Credentials::new(&identity, clock::now()).map_err(io::Error::other)?;
        let identity = Arc::new(identity);
        Ok(Self {
            transport: Transport::new(relay_url)?,
            access: Access::new(identity.clone(), store)?,
            identity,
            credentials: Arc::new(credentials),
            feed,
            log: Arc::new(Log {
                report,
                last: Mutex::default(),
            }),
        })
    }

    /// Decides who is let in, also while this runs.
    #[must_use]
    pub fn access(&self) -> Access {
        self.access.clone()
    }

    /// Connects to the relay, over and over. Never fails: Keeper trades without it.
    pub async fn run(self) -> Infallible {
        let mut wait = SHORTEST_WAIT;
        loop {
            let began = Instant::now();
            match self.connect().await {
                End::LinkRevoked if self.access.link_generation() != 0 => {
                    let line = "the relay ended the link to the account; the next paired phone that \
                                connects makes a new one";
                    self.log.line(line);
                    // From now on as a Keeper that has none.
                    self.access.forget_link();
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
            let generation = self.access.link_generation();
            let ticket = self.ticket(generation).await?;
            let mut socket = self.transport.websocket(CONNECT_PATH, &ticket).await?;
            self.hello(&mut socket).await?;
            Ok((socket, generation))
        };
        match connected.await {
            Ok((socket, generation)) => match self.serve(socket, generation).await {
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

    async fn ticket(&self, link_generation: u64) -> Result<String, End> {
        let mut nonce = [0; 16];
        getrandom::fill(&mut nonce).map_err(|error| Lost::new("cannot make a nonce", error))?;
        let claims = TicketClaims {
            protocol_version: PROTOCOL_VERSION,
            relay_host: self.transport.host().to_owned(),
            issued_at_ms: crate::status::time(clock::now()),
            nonce: nonce.to_vec(),
            link_generation,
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

    /// Serves devices until the connection ends. `generation` is the link that the
    /// relay takes the connection for.
    async fn serve(&self, mut socket: Socket, mut generation: u64) -> Result<Infallible, End> {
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
        let mut changes = self.access.changes();
        // When to open the window again, while it is open.
        let mut reopen: Option<Instant> = None;
        loop {
            // A link that was made on the connection before this one, and written down
            // only now. The relay lets nobody through until both agree.
            let stored = self.access.link_generation();
            if stored != 0 && stored != generation {
                return Err(Lost("the link has changed, connecting again".into()).into());
            }
            let now = Instant::now();
            match (self.access.needs_window(), reopen) {
                (true, Some(at)) if now < at => {}
                (true, _) => {
                    let open_for_ms = u32::try_from(WINDOW.as_millis()).unwrap_or(u32::MAX);
                    send(
                        &mut socket,
                        ToRelay::OpenPairing(OpenPairing { open_for_ms }),
                    )
                    .await?;
                    reopen = Some(now + WINDOW / 2);
                }
                (false, Some(_)) => {
                    send(&mut socket, ToRelay::ClosePairing(ClosePairing {})).await?;
                    reopen = None;
                }
                (false, None) => {}
            }
            select! {
                () = changes.next() => {}
                () = sleep_until(reopen.unwrap_or(now)), if reopen.is_some() => {}
                message = receive(&mut socket) => {
                    heard = Instant::now();
                    match message? {
                        Some(FromRelay::LinkRevoked(revoked))
                            if revoked.generation == self.access.link_generation() =>
                        {
                            return Err(End::LinkRevoked);
                        }
                        Some(message) => {
                            if let FromRelay::LinkEstablished(link) = &message {
                                generation = link.generation;
                            }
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
                Some((carrier_id, answer)) = devices.links.recv() => {
                    // One that is gone gets no link.
                    if devices.carriers.contains_key(&carrier_id) {
                        devices.linking.insert(carrier_id, answer);
                        let establish = ToRelay::EstablishLink(EstablishLink { carrier_id });
                        send(&mut socket, establish).await?;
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
    /// Devices that want a link, and who waits for the relay's answer.
    want_link: Sender<(u64, LinkAnswer)>,
    links: Receiver<(u64, LinkAnswer)>,
    linking: HashMap<u64, LinkAnswer>,
}

/// Gets the generation of the new link, or nothing if there is none.
type LinkAnswer = oneshot::Sender<u64>;

/// The way to a link for one connection of a device.
pub struct Link {
    carrier_id: u64,
    want_link: Sender<(u64, LinkAnswer)>,
}

impl Link {
    /// Has the relay link this Keeper to the account of the device. `None` if it
    /// does not.
    pub async fn establish(&self) -> Option<u64> {
        let (answer, established) = oneshot::channel();
        self.want_link.send((self.carrier_id, answer)).await.ok()?;
        timeout(LINK_TIMEOUT, established).await.ok()?.ok()
    }
}

impl<'a> Devices<'a> {
    fn new(service: &'a Service) -> Self {
        let (to_relay, outgoing) = mpsc::channel(MAX_OUTGOING);
        let (want_link, links) = mpsc::channel(MAX_CARRIERS);
        Self {
            service,
            carriers: HashMap::new(),
            last_id: 0,
            sessions: JoinSet::new(),
            to_relay,
            outgoing,
            want_link,
            links,
            linking: HashMap::new(),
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
                self.linking.remove(&closed.carrier_id);
            }
            FromRelay::LinkEstablished(link) => {
                let answer = self.linking.remove(&link.carrier_id);
                // 0 is no link.
                if let Some(answer) = answer.filter(|_| link.generation != 0) {
                    let _ = answer.send(link.generation);
                }
            }
            FromRelay::LinkRefused(refused) => {
                self.linking.remove(&refused.carrier_id);
                let reason = refused.reason().as_str_name();
                self.service.log.line(&format!("no link: {reason}"));
            }
            FromRelay::Welcome(_) | FromRelay::Heartbeat(_) | FromRelay::LinkRevoked(_) => {}
        }
        Ok(None)
    }

    fn open(&mut self, id: u64) -> Result<(), Lost> {
        let opened = Carrier::open(id, self.to_relay.clone());
        let (carrier, parts) = opened.map_err(|error| Lost::new("cannot open a carrier", error))?;
        self.carriers.insert(id, carrier);
        let service = self.service;
        let config = responder(service.credentials.clone(), service.access.clone());
        let link = Link {
            carrier_id: id,
            want_link: self.want_link.clone(),
        };
        let access = service.access.clone();
        let (feed, log) = (service.feed.clone(), service.log.clone());
        let to_relay = self.to_relay.clone();
        self.sessions.spawn(async move {
            let end = attend(parts, config, &link, &feed, &access, &log).await;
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

fn responder(credentials: Arc<Credentials>, access: Access) -> ResponderConfig {
    ResponderConfig::new(
        ResponderKeySelector::Select(Box::new(move |chosen| credentials.select(chosen))),
        Box::new(move |device| access.admit(device)),
    )
}

/// Lets a device in, serves it, and tells how that ended.
async fn attend(
    carrier: CarrierParts,
    config: ResponderConfig,
    link: &Link,
    feed: &StatusFeed,
    access: &Access,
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
    let Some(device) = session.peer_device() else {
        return "nobody knows whose it is".into();
    };
    let key = device.public_key;
    if device.admission == PeerAdmission::Untrusted {
        return pairing::serve_stranger(&session, access, &key, link, log).await;
    }
    // The middle of the key: every one begins with the same byte.
    let short = hex::encode(&key[1..5]);
    let id = link.carrier_id;
    log.line(&format!("device {short} is on connection {id}"));
    let link_again = async {
        match access.link_again(link.establish()).await {
            Ok(Some(_)) => log.line("there is a new link to the account"),
            Ok(None) => {}
            Err(error) => log.line(&error),
        }
        pending::<Infallible>().await
    };
    let peer = Peer::Device(key);
    select! {
        error = session::serve(&session, &peer, feed, access) => error.to_string(),
        () = access.removed(&key) => "the device was removed".into(),
        never = link_again => match never {},
    }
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
pub struct Log {
    report: Report,
    last: Mutex<String>,
}

impl Log {
    pub fn line(&self, line: &str) {
        let mut last = self.last.lock().unwrap_or_else(PoisonError::into_inner);
        if *last != line {
            line.clone_into(&mut last);
            (self.report)(line);
        }
    }
}
