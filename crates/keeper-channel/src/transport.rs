//! Bytes to the relay and back. Knows nothing about what they mean.

use std::fmt;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HeaderValue};
use hyper::{Request, Uri};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder, MaybeHttpsStream};
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::{TokioExecutor, TokioIo};
use rustls::{ClientConfig, RootCertStore, crypto::aws_lc_rs};
use sigla_channel::limits::MAX_SECURE_CHANNEL_FRAME;
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Error, Message};
use tokio_tungstenite::{WebSocketStream, client_async_with_config};
use tower_service::Service;

const TIMEOUT: Duration = Duration::from_secs(15);
const MAX_ANSWER: usize = 4_096;
/// A frame with its envelope.
const MAX_MESSAGE: usize = MAX_SECURE_CHANNEL_FRAME + 1_024;

type Connector = HttpsConnector<HttpConnector>;

/// Why the relay cannot be used right now. For people.
#[derive(Debug)]
pub struct Lost(pub String);

impl Lost {
    pub fn new(what: &str, error: impl fmt::Display) -> Self {
        Self(format!("{what}: {error}"))
    }
}

pub struct Transport {
    /// Without a slash at the end.
    base_url: String,
    host: String,
    connector: Connector,
    http: Client<Connector, Full<Bytes>>,
}

impl Transport {
    pub fn new(base_url: &str) -> io::Result<Self> {
        let base_url = base_url.trim_end_matches('/').to_owned();
        let uri: Uri = base_url.parse().map_err(io::Error::other)?;
        let host = uri
            .host()
            .ok_or_else(|| io::Error::other("the address of the relay has no host"))?
            .to_owned();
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
        let connector = HttpsConnectorBuilder::new()
            .with_tls_config(tls)
            .https_or_http()
            .enable_http1()
            .wrap_connector(tcp);
        Ok(Self {
            base_url,
            host,
            http: Client::builder(TokioExecutor::new()).build(connector.clone()),
            connector,
        })
    }

    pub fn host(&self) -> &str {
        &self.host
    }

    pub async fn post(&self, path: &str, body: Vec<u8>) -> Result<Bytes, Lost> {
        let failed = |error: &dyn fmt::Display| Lost::new("cannot ask the relay", error);
        let request = Request::post(format!("{}{path}", self.base_url))
            .header(CONTENT_TYPE, "application/x-protobuf")
            .body(Full::from(body))
            .map_err(|error| failed(&error))?;
        let exchange = async {
            let answer = self.http.request(request).await;
            let answer = answer.map_err(|error| failed(&chain(&error)))?;
            if !answer.status().is_success() {
                return Err(failed(&answer.status()));
            }
            let body = Limited::new(answer.into_body(), MAX_ANSWER).collect().await;
            Ok(body.map_err(|error| failed(&error))?.to_bytes())
        };
        let answer = timeout(TIMEOUT, exchange).await;
        answer.map_err(|_| failed(&"timed out"))?
    }

    /// `token` goes into a header, so that no address has it.
    pub async fn websocket(&self, path: &str, token: &str) -> Result<Socket, Lost> {
        let failed = |error: &dyn fmt::Display| Lost::new("cannot connect to the relay", error);
        let uri: Uri = format!("{}{path}", self.base_url)
            .parse()
            .map_err(|error| failed(&error))?;
        // The same address with the scheme that the handshake asks for.
        let url = format!("ws{}{path}", self.base_url.trim_start_matches("http"));
        let mut request = url.into_client_request().map_err(|error| failed(&error))?;
        let mut token = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| failed(&"the ticket has characters that are not allowed"))?;
        token.set_sensitive(true);
        request.headers_mut().insert(AUTHORIZATION, token);
        let mut config = WebSocketConfig::default();
        config.max_message_size = Some(MAX_MESSAGE);
        config.max_frame_size = Some(MAX_MESSAGE);

        let mut connector = self.connector.clone();
        let connect = async {
            let stream = connector.call(uri).await.map_err(|error| failed(&error))?;
            let stream = TokioIo::new(stream);
            let connected = client_async_with_config(request, stream, Some(config)).await;
            let (stream, _) = connected.map_err(|error| match error {
                // The rest of the answer is not for the log.
                Error::Http(answer) => failed(&answer.status()),
                other => failed(&other),
            })?;
            Ok(Socket(stream))
        };
        let connected = timeout(TIMEOUT, connect).await;
        connected.map_err(|_| failed(&"timed out"))?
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

pub struct Socket(WebSocketStream<TokioIo<MaybeHttpsStream<TokioIo<TcpStream>>>>);

impl Socket {
    pub async fn send(&mut self, bytes: Vec<u8>) -> Result<(), Lost> {
        match timeout(TIMEOUT, self.0.send(Message::binary(bytes))).await {
            Ok(sent) => sent.map_err(|error| Lost::new("lost the relay", error)),
            Err(_) => Err(Lost("the relay stopped reading".into())),
        }
    }

    /// The next binary message. Can be dropped without losing one.
    pub async fn next(&mut self) -> Result<Bytes, Lost> {
        loop {
            match self.0.next().await {
                Some(Ok(Message::Binary(bytes))) => return Ok(bytes),
                Some(Ok(Message::Close(frame))) => {
                    let code = frame.map_or(1005, |frame| u16::from(frame.code));
                    let why = match code {
                        4401 => " (the link was revoked)",
                        4409 => " (another Keeper with the same identity has connected)",
                        _ => "",
                    };
                    return Err(Lost(format!("the relay hung up with code {code}{why}")));
                }
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(_)) => return Err(Lost("the relay sent text".into())),
                Some(Err(error)) => return Err(Lost::new("lost the relay", error)),
                None => return Err(Lost("the relay hung up".into())),
            }
        }
    }
}
