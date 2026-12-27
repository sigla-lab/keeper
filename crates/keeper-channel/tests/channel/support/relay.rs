//! A relay on this machine. It follows `protocol/proto/sigla/keeper/relay/v1` and,
//! where that leaves it open, what the real one does: one Keeper, one link, tickets
//! that work once. A test can make it misbehave.

use std::collections::{BTreeMap, BTreeSet};
use std::convert::Infallible;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use ed25519_dalek::{Signature, VerifyingKey};
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::header::{
    AUTHORIZATION, CONNECTION, HeaderValue, SEC_WEBSOCKET_ACCEPT, SEC_WEBSOCKET_KEY, UPGRADE,
};
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use keeper_protocol::prost::Message as _;
use keeper_protocol::sigla::keeper::identity::v1::SignedChannelKeyCertificate;
use keeper_protocol::sigla::keeper::relay::v1::{
    CarrierClosed, CarrierOpened, ClientFrame, ClientRefusalReason, ClientRefused, ClientToRelay,
    IssueTicketRequest, IssueTicketResponse, KeeperFrame, KeeperStatus, KeeperToRelay,
    KeeperWelcome, LinkEstablished, LinkRefusalReason, LinkRefused, LinkRevoked, RelayHeartbeat,
    RelayToClient, RelayToKeeper, TicketClaims, TicketIssued, TicketRefusalReason, TicketRefused,
    client_to_relay, issue_ticket_response, keeper_to_relay, relay_to_client, relay_to_keeper,
};
use keeper_protocol::{PROTOCOL_VERSION, context, signing_input};
use tokio::net::TcpListener;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::handshake::derive_accept_key;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, Role};
use tokio_tungstenite::tungstenite::{Message, protocol::frame::coding::CloseCode};

/// What a client shows to be let in. The real relay takes the user's session.
pub const ACCOUNT: &str = "the-account";

/// Which frames the relay changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tamper {
    ToKeeper,
    ToDevice,
}

/// What the relay does when Keeper wants a link.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Linking {
    #[default]
    Works,
    Refused,
}

/// To one end: a message, or the code to hang up with.
enum Down {
    Message(Vec<u8>),
    Close(u16),
}

type Line = UnboundedSender<Down>;

struct KeeperLine {
    line: Line,
    number: u64,
    generation: u64,
    /// Whether clients get in without a link.
    is_window_open: bool,
    certificate: Option<SignedChannelKeyCertificate>,
}

struct Client {
    line: Line,
    /// 0 before the first frame.
    carrier: u64,
    /// The link it came in with, or 0 if the window was open.
    generation: u64,
}

#[derive(Default)]
struct State {
    connections: u64,
    keeper_id: String,
    keeper: Option<KeeperLine>,
    /// By the number of the connection.
    clients: BTreeMap<u64, Client>,
    last_carrier: u64,
    /// The link to `ACCOUNT`, or 0.
    link: u64,
    last_link: u64,
    linking: Linking,
    /// Windows that Keeper has opened and closed.
    windows: Vec<bool>,
    nonces: BTreeSet<Vec<u8>>,
    /// The secret of the one that is valid, and its link.
    ticket: Option<(String, u64)>,
    tickets: Vec<String>,
    heartbeats: Vec<bool>,
    closed_by_keeper: Vec<u64>,
    tamper: Option<Tamper>,
    is_mute: bool,
    old_certificate: Option<SignedChannelKeyCertificate>,
}

pub struct Relay {
    pub url: String,
    state: Arc<Mutex<State>>,
}

impl Relay {
    /// `link` is the generation of the link to [`ACCOUNT`].
    pub async fn start(link: u64) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(State {
            link,
            last_link: link,
            ..State::default()
        }));
        let shared = state.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let state = shared.clone();
                let service = service_fn(move |request| answer(request, state.clone()));
                tokio::spawn(async move {
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .with_upgrades()
                        .await;
                });
            }
        });
        Self { url, state }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    pub fn is_online(&self) -> bool {
        let state = self.state();
        let keeper = state.keeper.as_ref();
        keeper.is_some_and(|keeper| keeper.certificate.is_some())
    }

    /// The generation that Keeper connected with.
    pub fn keepers_link(&self) -> Option<u64> {
        self.state().keeper.as_ref().map(|keeper| keeper.generation)
    }

    /// Every ticket there ever was.
    pub fn tickets(&self) -> Vec<String> {
        self.state().tickets.clone()
    }

    /// Whether each heartbeat said that something is trading.
    pub fn heartbeats(&self) -> Vec<bool> {
        self.state().heartbeats.clone()
    }

    pub fn closed_by_keeper(&self) -> usize {
        self.state().closed_by_keeper.len()
    }

    pub fn link(&self) -> u64 {
        self.state().link
    }

    pub fn set_linking(&self, linking: Linking) {
        self.state().linking = linking;
    }

    pub fn is_window_open(&self) -> bool {
        let state = self.state();
        state.keeper.as_ref().is_some_and(|k| k.is_window_open)
    }

    pub fn tamper(&self, tamper: Option<Tamper>) {
        self.state().tamper = tamper;
    }

    /// Says nothing to Keeper any more, but keeps the connection.
    pub fn mute(&self, is_mute: bool) {
        self.state().is_mute = is_mute;
    }

    /// From now on, clients get this certificate and not the current one.
    pub fn hand_out(&self, certificate: SignedChannelKeyCertificate) {
        self.state().old_certificate = Some(certificate);
    }

    pub fn cut_keeper(&self) {
        let mut state = self.state();
        let keeper = state.keeper.take().unwrap();
        keeper.line.send(Down::Close(1012)).unwrap();
        state.drop_clients();
    }

    pub fn cut_clients(&self) {
        let mut state = self.state();
        for client in std::mem::take(&mut state.clients).into_values() {
            let _ = client.line.send(Down::Close(1012));
            state.to_keeper(relay_to_keeper::Message::CarrierClosed(CarrierClosed {
                carrier_id: client.carrier,
            }));
        }
    }

    pub fn revoke_link(&self) {
        self.state().end_link();
    }
}

impl State {
    fn end_link(&mut self) {
        let generation = std::mem::take(&mut self.link);
        self.to_keeper(relay_to_keeper::Message::LinkRevoked(LinkRevoked {
            generation,
        }));
        if let Some(keeper) = self.keeper.take() {
            let _ = keeper.line.send(Down::Close(4401));
        }
        self.drop_clients();
    }

    fn to_keeper(&self, message: relay_to_keeper::Message) {
        if self.is_mute {
            return;
        }
        if let Some(keeper) = &self.keeper {
            let envelope = RelayToKeeper {
                protocol_version: PROTOCOL_VERSION,
                message: Some(message),
            };
            let _ = keeper.line.send(Down::Message(envelope.encode_to_vec()));
        }
    }

    fn drop_clients(&mut self) {
        for client in std::mem::take(&mut self.clients).into_values() {
            let _ = client.line.send(Down::Close(4410));
        }
    }

    fn status(&self) -> relay_to_client::Message {
        let keeper = self.keeper.as_ref();
        let certificate = keeper.and_then(|keeper| keeper.certificate.clone());
        relay_to_client::Message::KeeperStatus(KeeperStatus {
            online: certificate.is_some(),
            last_heartbeat_ms: now(),
            channel_key_certificate: certificate
                .map(|current| self.old_certificate.clone().unwrap_or(current)),
        })
    }

    /// `false` if the message breaks the rules.
    fn hear_keeper(&mut self, bytes: &[u8]) -> bool {
        let envelope = KeeperToRelay::decode(bytes).unwrap();
        assert_eq!(envelope.protocol_version, PROTOCOL_VERSION);
        let keeper = self.keeper.as_mut().unwrap();
        match envelope.message.unwrap() {
            keeper_to_relay::Message::Hello(hello) => {
                let is_first = keeper.certificate.is_none();
                keeper.certificate = hello.channel_key_certificate;
                let welcome = KeeperWelcome {
                    heartbeat_interval_ms: 200,
                    link_generation: keeper.generation,
                };
                if is_first {
                    self.to_keeper(relay_to_keeper::Message::Welcome(welcome));
                }
                self.keeper.as_ref().unwrap().certificate.is_some()
            }
            _ if keeper.certificate.is_none() => false,
            keeper_to_relay::Message::Heartbeat(beat) => {
                self.heartbeats.push(beat.has_live_deployment);
                self.to_keeper(relay_to_keeper::Message::Heartbeat(RelayHeartbeat {}));
                true
            }
            keeper_to_relay::Message::Frame(mut frame) => {
                if self.tamper == Some(Tamper::ToDevice) {
                    *frame.payload.last_mut().unwrap() ^= 1;
                }
                let is_window_open = keeper.is_window_open;
                let mut clients = self.clients.values();
                if let Some(client) = clients.find(|c| c.carrier == frame.carrier_id)
                    // The real one looks at every frame.
                    && (is_window_open || client.generation != 0)
                {
                    let payload = frame.payload;
                    let message = relay_to_client::Message::Frame(ClientFrame { payload });
                    let _ = client.line.send(Down::Message(for_client(message)));
                }
                true
            }
            keeper_to_relay::Message::CloseCarrier(close) => {
                self.closed_by_keeper.push(close.carrier_id);
                let mut clients = self.clients.iter();
                let found = clients.find(|(_, client)| client.carrier == close.carrier_id);
                if let Some(number) = found.map(|(number, _)| *number) {
                    let client = self.clients.remove(&number).unwrap();
                    let _ = client.line.send(Down::Close(1000));
                }
                true
            }
            keeper_to_relay::Message::OpenPairing(open) => {
                assert!((1..=600_000).contains(&open.open_for_ms));
                keeper.is_window_open = true;
                self.windows.push(true);
                true
            }
            keeper_to_relay::Message::ClosePairing(_) => {
                keeper.is_window_open = false;
                self.windows.push(false);
                self.clients.retain(|_, client| {
                    if client.generation == 0 {
                        let _ = client.line.send(Down::Close(4401));
                    }
                    client.generation != 0
                });
                true
            }
            keeper_to_relay::Message::EstablishLink(establish) => {
                self.establish_link(establish.carrier_id);
                true
            }
            keeper_to_relay::Message::RevokeLink(revoke) => {
                assert_eq!(revoke.generation, self.link);
                self.end_link();
                true
            }
        }
    }

    fn establish_link(&mut self, carrier_id: u64) {
        let is_there = self.clients.values().any(|c| c.carrier == carrier_id);
        if !is_there {
            let closed = CarrierClosed { carrier_id };
            return self.to_keeper(relay_to_keeper::Message::CarrierClosed(closed));
        }
        if self.linking == Linking::Refused {
            return self.to_keeper(relay_to_keeper::Message::LinkRefused(LinkRefused {
                carrier_id,
                reason: LinkRefusalReason::Unavailable.into(),
            }));
        }
        assert_eq!(self.link, 0, "Keeper has a link already");
        self.last_link += 1;
        let generation = self.last_link;
        self.link = generation;
        self.keeper.as_mut().unwrap().generation = generation;
        for client in self.clients.values_mut() {
            client.generation = generation;
        }
        self.to_keeper(relay_to_keeper::Message::LinkEstablished(LinkEstablished {
            carrier_id,
            generation,
        }));
    }

    fn hear_client(&mut self, number: u64, bytes: &[u8]) {
        let envelope = ClientToRelay::decode(bytes).unwrap();
        assert_eq!(envelope.protocol_version, PROTOCOL_VERSION);
        let Some(client_to_relay::Message::Frame(mut frame)) = envelope.message else {
            return;
        };
        let Some(client) = self.clients.get_mut(&number) else {
            return;
        };
        let is_new = client.carrier == 0;
        if is_new {
            self.last_carrier += 1;
            client.carrier = self.last_carrier;
        }
        let carrier_id = client.carrier;
        if is_new {
            let opened = CarrierOpened { carrier_id };
            self.to_keeper(relay_to_keeper::Message::CarrierOpened(opened));
        } else if self.tamper == Some(Tamper::ToKeeper) {
            *frame.payload.last_mut().unwrap() ^= 1;
        }
        self.to_keeper(relay_to_keeper::Message::Frame(KeeperFrame {
            carrier_id,
            payload: frame.payload,
        }));
    }

    fn issue_ticket(&mut self, body: &[u8]) -> issue_ticket_response::Result {
        let request = IssueTicketRequest::decode(body).unwrap();
        assert_eq!(request.protocol_version, PROTOCOL_VERSION);
        let refuse = |reason: TicketRefusalReason| {
            issue_ticket_response::Result::Refused(TicketRefused {
                reason: reason.into(),
                relay_time_ms: now(),
                ..TicketRefused::default()
            })
        };
        let signed = request.signed_claims.unwrap();
        let key = VerifyingKey::try_from(&*request.identity_public_key).unwrap();
        let signature = Signature::from_slice(&signed.signature).unwrap();
        let input = signing_input(context::RELAY_TICKET, &signed.claims);
        let is_genuine = key.verify_strict(&input, &signature).is_ok();
        let claims = TicketClaims::decode(&*signed.claims).unwrap();
        if !is_genuine
            || claims.protocol_version != PROTOCOL_VERSION
            || claims.relay_host != "127.0.0.1"
            || claims.nonce.len() != 16
            || !self.nonces.insert(claims.nonce)
        {
            return refuse(TicketRefusalReason::Invalid);
        }
        if claims.issued_at_ms.abs_diff(now()) > 60_000 {
            return refuse(TicketRefusalReason::ClockSkew);
        }
        if claims.link_generation != 0 && claims.link_generation != self.link {
            return refuse(TicketRefusalReason::LinkRevoked);
        }
        self.keeper_id = hex::encode(&request.identity_public_key);
        let ticket = format!("{}.secret-{}", self.keeper_id, self.tickets.len());
        self.ticket = Some((ticket.clone(), claims.link_generation));
        self.tickets.push(ticket.clone());
        issue_ticket_response::Result::Issued(TicketIssued {
            ticket,
            expires_at_ms: now() + 60_000,
        })
    }
}

async fn answer(
    mut request: Request<Incoming>,
    state: Arc<Mutex<State>>,
) -> Result<Response<Full<Bytes>>, Infallible> {
    let status = |code: StatusCode| {
        let mut response = Response::new(Full::default());
        *response.status_mut() = code;
        Ok(response)
    };
    let path = request.uri().path().to_owned();
    if request.method() == Method::POST && path == "/v1/keeper/ticket" {
        let body = request.into_body().collect().await.unwrap().to_bytes();
        let response = IssueTicketResponse {
            protocol_version: PROTOCOL_VERSION,
            result: Some(state.lock().unwrap().issue_ticket(&body)),
        };
        return Ok(Response::new(Full::from(response.encode_to_vec())));
    }

    let bearer = request.headers().get(AUTHORIZATION);
    let bearer = bearer.and_then(|value| value.to_str().ok()?.strip_prefix("Bearer "));
    let Some(bearer) = bearer.map(str::to_owned) else {
        return status(StatusCode::UNAUTHORIZED);
    };
    let (line, down) = unbounded_channel();
    let number;
    let is_keeper = path == "/v1/keeper/connect";
    {
        let mut state = state.lock().unwrap();
        state.connections += 1;
        number = state.connections;
        if is_keeper {
            let ticket = state.ticket.take_if(|(ticket, _)| *ticket == bearer);
            let Some((_, generation)) = ticket else {
                return status(StatusCode::UNAUTHORIZED);
            };
            state.last_carrier = 0;
            let keeper = KeeperLine {
                line,
                number,
                generation,
                is_window_open: false,
                certificate: None,
            };
            if let Some(previous) = state.keeper.replace(keeper) {
                let _ = previous.line.send(Down::Close(4409));
                state.drop_clients();
            }
        } else {
            let expected = format!("/v1/keepers/{}/connect", state.keeper_id);
            if path != expected || bearer != ACCOUNT {
                return status(StatusCode::UNAUTHORIZED);
            }
            let generation = state.keeper.as_ref().map(|keeper| keeper.generation);
            let is_linked = state.link != 0 && generation.is_none_or(|g| g == state.link);
            let is_window_open = state.keeper.as_ref().is_some_and(|k| k.is_window_open);
            if !is_linked && !is_window_open {
                let refused = relay_to_client::Message::Refused(ClientRefused {
                    reason: ClientRefusalReason::NotLinked.into(),
                    ..ClientRefused::default()
                });
                line.send(Down::Message(for_client(refused))).unwrap();
                line.send(Down::Close(4401)).unwrap();
            } else {
                let status = for_client(state.status());
                line.send(Down::Message(status)).unwrap();
                let client = Client {
                    line,
                    carrier: 0,
                    generation: if is_linked { state.link } else { 0 },
                };
                state.clients.insert(number, client);
            }
        }
    }

    let key = request.headers().get(SEC_WEBSOCKET_KEY).unwrap();
    let accept = derive_accept_key(key.as_bytes());
    let upgrade = hyper::upgrade::on(&mut request);
    tokio::spawn(async move {
        let stream = TokioIo::new(upgrade.await.unwrap());
        let socket = WebSocketStream::from_raw_socket(stream, Role::Server, None).await;
        run(socket, down, number, is_keeper, state).await;
    });
    let mut response = Response::new(Full::default());
    *response.status_mut() = StatusCode::SWITCHING_PROTOCOLS;
    let headers = response.headers_mut();
    headers.insert(UPGRADE, HeaderValue::from_static("websocket"));
    headers.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert(SEC_WEBSOCKET_ACCEPT, accept.parse().unwrap());
    Ok(response)
}

async fn run(
    mut socket: WebSocketStream<TokioIo<hyper::upgrade::Upgraded>>,
    mut down: UnboundedReceiver<Down>,
    number: u64,
    is_keeper: bool,
    state: Arc<Mutex<State>>,
) {
    loop {
        let code = tokio::select! {
            biased;
            message = down.recv() => match message {
                Some(Down::Message(bytes)) => {
                    let _ = socket.send(Message::binary(bytes)).await;
                    continue;
                }
                Some(Down::Close(code)) => code,
                None => return,
            },
            message = socket.next() => {
                let mut state = state.lock().unwrap();
                match message {
                    Some(Ok(Message::Binary(bytes))) if is_keeper => {
                        let is_current =
                            state.keeper.as_ref().is_some_and(|keeper| keeper.number == number);
                        if !is_current || state.hear_keeper(&bytes) {
                            continue;
                        }
                        4400
                    }
                    Some(Ok(Message::Binary(bytes))) => {
                        state.hear_client(number, &bytes);
                        continue;
                    }
                    Some(Ok(_)) => continue,
                    Some(Err(_)) | None => {
                        if is_keeper {
                            if state.keeper.take_if(|keeper| keeper.number == number).is_some() {
                                state.drop_clients();
                            }
                        } else if let Some(client) = state.clients.remove(&number)
                            && client.carrier != 0
                        {
                            let carrier_id = client.carrier;
                            let closed = CarrierClosed { carrier_id };
                            state.to_keeper(relay_to_keeper::Message::CarrierClosed(closed));
                        }
                        return;
                    }
                }
            }
        };
        let frame = CloseFrame {
            code: CloseCode::from(code),
            reason: "".into(),
        };
        let _ = socket.close(Some(frame)).await;
        return;
    }
}

fn for_client(message: relay_to_client::Message) -> Vec<u8> {
    let envelope = RelayToClient {
        protocol_version: PROTOCOL_VERSION,
        message: Some(message),
    };
    envelope.encode_to_vec()
}

pub fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    since.as_millis().try_into().unwrap()
}
