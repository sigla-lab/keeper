//! Bytes in and out. Knows nothing about what they mean.
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full};
use hyper::{Request, Uri, body::Bytes, header::CONTENT_TYPE};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder, MaybeHttpsStream};
use hyper_util::{
    client::legacy::{Client, connect::HttpConnector},
    rt::{TokioExecutor, TokioIo},
};
use rustls::{ClientConfig, RootCertStore, crypto::aws_lc_rs};
use std::{fmt, future::Future, io, sync::Arc, time::Duration};
use tokio::{
    net::TcpStream,
    select,
    time::{Instant, Interval, interval_at, sleep_until, timeout},
};
use tokio_tungstenite::{WebSocketStream, client_async, tungstenite::Message};
use tower_service::Service;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const ANSWER_TIMEOUT: Duration = Duration::from_secs(15);
/// The server closes a connection on which it has sent nothing for 60 seconds:
/// <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/websocket/timeouts-and-heartbeats>.
const PING_EVERY: Duration = Duration::from_secs(20);
/// Two pings without an answer.
const SILENCE: Duration = Duration::from_secs(45);

type Connector = HttpsConnector<HttpConnector>;
type Stream = WebSocketStream<TokioIo<MaybeHttpsStream<TokioIo<TcpStream>>>>;

#[derive(Debug)]
pub(crate) enum PostError {
    /// There was no connection, so nothing was sent.
    NotSent(String),
    /// The request may have arrived.
    NoAnswer(String),
}

/// Why a WebSocket can no longer be used.
#[derive(Debug)]
pub(crate) struct Lost(pub String);

impl Lost {
    fn new(what: &str, error: impl fmt::Display) -> Self {
        Self(format!("{what}: {error}"))
    }
}

pub(crate) struct Transport {
    base_url: String,
    connector: Connector,
    http: Client<Connector, Full<Bytes>>,
}

impl Transport {
    pub fn new(base_url: &str) -> io::Result<Self> {
        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        let tls = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(io::Error::other)?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let mut tcp = HttpConnector::new();
        tcp.enforce_http(false);
        tcp.set_nodelay(true);
        tcp.set_connect_timeout(Some(CONNECT_TIMEOUT));
        let connector = HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_or_http()
            .enable_http1()
            .wrap_connector(tcp);
        let http = Client::builder(TokioExecutor::new())
            // Well below what servers use. A connection that the server is just
            // closing would leave the outcome of an order unknown.
            .pool_idle_timeout(Duration::from_secs(20))
            .build(connector.clone());
        Ok(Self {
            base_url: base_url.trim_end_matches('/').to_owned(),
            connector,
            http,
        })
    }

    /// Returns the HTTP status and the body.
    pub async fn post(&self, path: &str, body: String) -> Result<(u16, String), PostError> {
        let request = Request::post(format!("{}{path}", self.base_url))
            .header(CONTENT_TYPE, "application/json")
            .body(Full::from(body))
            .map_err(|error| PostError::NotSent(error.to_string()))?;
        let exchange = async {
            let answer = self.http.request(request).await.map_err(|error| {
                if error.is_connect() {
                    PostError::NotSent(chain(&error))
                } else {
                    PostError::NoAnswer(chain(&error))
                }
            })?;
            let status = answer.status().as_u16();
            let body = answer.into_body().collect().await;
            let body = body.map_err(|error| PostError::NoAnswer(chain(&error)))?;
            Ok((
                status,
                String::from_utf8_lossy(&body.to_bytes()).into_owned(),
            ))
        };
        timeout(ANSWER_TIMEOUT, exchange)
            .await
            .unwrap_or_else(|_| Err(PostError::NoAnswer("timed out".into())))
    }

    pub async fn websocket(&self) -> Result<Socket, Lost> {
        let failed = |error: &dyn fmt::Display| Lost::new("cannot connect", error);
        let uri: Uri = format!("{}/ws", self.base_url)
            .parse()
            .map_err(|error| failed(&error))?;
        // The same address with the scheme that the handshake asks for.
        let ws_url = format!("ws{}/ws", self.base_url.trim_start_matches("http"));
        let mut connector = self.connector.clone();
        let connect = async {
            let stream = connector.call(uri).await.map_err(|error| failed(&error))?;
            let (stream, _) = client_async(ws_url, TokioIo::new(stream))
                .await
                .map_err(|error| failed(&error))?;
            Ok(stream)
        };
        let stream = timeout(CONNECT_TIMEOUT, connect)
            .await
            .map_err(|_| failed(&"timed out"))??;
        let now = Instant::now();
        Ok(Socket {
            stream,
            ping: interval_at(now + PING_EVERY, PING_EVERY),
            heard: now,
        })
    }
}

/// The causes matter: hyper's own message is only "client error (Connect)".
fn chain(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut next = error.source();
    while let Some(cause) = next {
        text = format!("{text}: {cause}");
        next = cause.source();
    }
    text
}

pub(crate) struct Socket {
    stream: Stream,
    ping: Interval,
    heard: Instant,
}

impl Socket {
    pub async fn send(&mut self, text: String) -> Result<(), Lost> {
        give_up_after(ANSWER_TIMEOUT, self.stream.send(Message::text(text))).await
    }

    /// The next text message. Keeps the connection alive while waiting, so it has
    /// to be called all the time. Can be dropped without losing a message.
    pub async fn next(&mut self) -> Result<String, Lost> {
        loop {
            select! {
                message = self.stream.next() => {
                    self.heard = Instant::now();
                    match message {
                        Some(Ok(Message::Text(text))) => return Ok(text.as_str().to_owned()),
                        Some(Ok(Message::Close(frame))) => {
                            let frame = frame.map(|frame| frame.to_string());
                            return Err(Lost::new("closed by the server", frame.unwrap_or_default()));
                        }
                        Some(Ok(_)) => {}
                        Some(Err(error)) => return Err(Lost::new("connection lost", error)),
                        None => return Err(Lost("connection closed".into())),
                    }
                }
                _ = self.ping.tick() => self.send(r#"{"method":"ping"}"#.into()).await?,
                () = sleep_until(self.heard + SILENCE) => {
                    return Err(Lost("the server went silent".into()));
                }
            }
        }
    }
}

async fn give_up_after<T, E: fmt::Display>(
    limit: Duration,
    work: impl Future<Output = Result<T, E>>,
) -> Result<T, Lost> {
    match timeout(limit, work).await {
        Ok(result) => result.map_err(|error| Lost::new("connection lost", error)),
        Err(_) => Err(Lost("the server stopped reading".into())),
    }
}
