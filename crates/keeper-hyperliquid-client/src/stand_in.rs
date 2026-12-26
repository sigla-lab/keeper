//! A stand-in for Hyperliquid on this machine that plays back `testdata/`.
use crate::{Client, Config, limiter::Limiter};
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Full};
use hyper::{Request, Response, StatusCode, body::Incoming, service::service_fn};
use hyper_util::rt::TokioIo;
use keeper_hyperliquid::Network;
use serde_json::Value;
use std::{
    collections::HashMap,
    convert::Infallible,
    future::pending,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{net::TcpListener, net::TcpStream, time::sleep};
use tokio_tungstenite::{accept_async, tungstenite::Message};

/// What a request to `/exchange` or `/info` gets. `None` closes the connection
/// without an answer.
pub type Answer = Option<(u16, String)>;

/// Long enough for a message to arrive on this machine.
const MOMENT: Duration = Duration::from_millis(100);

/// What reaches the client first after it has subscribed.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum First {
    History,
    Live,
}

type Log<T> = Arc<Mutex<Vec<T>>>;

/// One recorded connection.
#[derive(Clone, Default)]
pub struct Connection {
    /// Subscription type, and what the server sent from the answer to it until the
    /// answer to the next one.
    pub subscribed: Vec<(String, Vec<String>)>,
    /// The answers to the questions asked over this connection's time.
    pub reads: HashMap<String, Vec<Value>>,
    pub cut: bool,
}

pub struct Recording {
    /// The account had been used before.
    pub start: u64,
    pub connections: Vec<Connection>,
    /// HTTP status and body of the actions that failed.
    pub failures: HashMap<String, (u16, String)>,
}

pub fn recording() -> Recording {
    let mut recording = Recording {
        start: 0,
        connections: Vec::new(),
        failures: HashMap::new(),
    };
    for line in include_str!("../testdata/testnet.jsonl").lines() {
        let line: Value = serde_json::from_str(line).unwrap();
        let text = |key: &str| line[key].as_str().unwrap().to_owned();
        if line["case"].is_string() {
            let status = line["status"].as_u64().unwrap().try_into().unwrap();
            recording
                .failures
                .insert(text("case"), (status, text("body")));
            continue;
        }
        if let Some(start) = line["start"].as_u64() {
            recording.start = start;
            continue;
        }
        let index: usize = line["connection"].as_u64().unwrap().try_into().unwrap();
        recording
            .connections
            .resize_with(recording.connections.len().max(index), Connection::default);
        let connection = &mut recording.connections[index - 1];
        if line["message"].is_string() {
            let message = text("message");
            let parsed: Value = serde_json::from_str(&message).unwrap();
            let subscribed = &mut connection.subscribed;
            if let Some(kind) = parsed["data"]["subscription"]["type"].as_str() {
                subscribed.push((kind.into(), Vec::new()));
            }
            subscribed.last_mut().unwrap().1.push(message);
        } else if line["read"].is_string() {
            let answer = line["answer"].as_array().unwrap().clone();
            connection.reads.insert(text("read"), answer);
        } else {
            connection.cut = true;
        }
    }
    recording
}

pub struct StandIn {
    pub url: String,
    /// Every subscription that arrived, per connection.
    pub subscriptions: Log<Vec<Value>>,
    /// Every request to `/exchange` and `/info`, in the order of arrival.
    pub requests: Log<Value>,
}

impl StandIn {
    /// Answers every request with what `answer` returns.
    pub async fn new(answer: impl Fn(&Value) -> Answer + Send + Sync + 'static) -> Self {
        Self::start(Vec::new(), First::History, Arc::new(answer)).await
    }

    /// Plays the connections one after the other, and answers questions with what
    /// was recorded for the connection that is open.
    pub async fn replay(connections: Vec<Connection>, first: First) -> Self {
        Self::start(connections, first, Arc::new(|_: &Value| None)).await
    }

    pub fn client(&self, limiter: Limiter) -> Client {
        let config = Config {
            base_url: self.url.clone(),
            ..Config::new(Network::Testnet)
        };
        Client::with_limiter(&config, limiter).unwrap()
    }

    async fn start(
        connections: Vec<Connection>,
        first: First,
        answer: Arc<dyn Fn(&Value) -> Answer + Send + Sync>,
    ) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let stand_in = Self {
            url: format!("http://{}", listener.local_addr().unwrap()),
            subscriptions: Arc::default(),
            requests: Arc::default(),
        };
        let subscriptions = stand_in.subscriptions.clone();
        let requests = stand_in.requests.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                let (connections, subscriptions) = (connections.clone(), subscriptions.clone());
                let (requests, answer) = (requests.clone(), answer.clone());
                let log = (subscriptions.clone(), requests.clone());
                let played = connections.clone();
                let service = service_fn(move |request: Request<Incoming>| {
                    let (requests, answer) = (requests.clone(), answer.clone());
                    let open = subscriptions.lock().unwrap().len();
                    let open = connections.get(open.wrapping_sub(1)).cloned();
                    async move {
                        let body = request.into_body().collect().await.unwrap().to_bytes();
                        let request: Value = serde_json::from_slice(&body).unwrap();
                        requests.lock().unwrap().push(request.clone());
                        if first == First::Live {
                            sleep(MOMENT).await;
                        }
                        let answer = match open {
                            _ if request["type"] == "meta" => Some((
                                200,
                                r#"{"universe":[{"name":"BTC","szDecimals":5,"maxLeverage":40}]}"#
                                    .into(),
                            )),
                            Some(connection) => Some(read(&connection, &request)),
                            None => answer(&request),
                        };
                        let (status, body) = answer.ok_or("hang up")?;
                        let mut response = Response::new(Full::<hyper::body::Bytes>::from(body));
                        *response.status_mut() = StatusCode::from_u16(status).unwrap();
                        Ok::<_, &str>(response)
                    }
                });
                tokio::spawn(async move {
                    // A client may connect and send nothing yet.
                    let mut start = [0; 7];
                    stream.peek(&mut start).await.unwrap();
                    if start.starts_with(b"GET /ws") {
                        play(stream, played, log.0, log.1, first).await;
                        return;
                    }
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
            }
        });
        stand_in
    }
}

/// The recorded answer from the requested time on. Hyperliquid includes the
/// start, and for candles the one that is open at the start. A page has 500 items,
/// the smaller of the two numbers in the documentation. What was not recorded
/// fails.
fn read(connection: &Connection, request: &Value) -> (u16, String) {
    let start = request["startTime"]
        .as_u64()
        .or(request["req"]["startTime"].as_u64());
    let Some(recorded) = connection.reads.get(request["type"].as_str().unwrap()) else {
        return (500, "null".into());
    };
    let time = |item: &Value| {
        let time = [&item["time"], &item["fill"]["time"], &item["T"]];
        time.into_iter().find_map(Value::as_u64).unwrap_or(u64::MAX)
    };
    let from_start = recorded.iter().filter(|item| Some(time(item)) >= start);
    let page: Vec<_> = from_start.take(500).collect();
    (200, serde_json::to_string(&page).unwrap())
}

async fn play(
    stream: TcpStream,
    connections: Vec<Connection>,
    subscriptions: Log<Vec<Value>>,
    requests: Log<Value>,
    first: First,
) -> Option<Infallible> {
    let mut socket = accept_async(stream).await.ok()?;
    let asked = requests.lock().unwrap().len();
    let index = {
        let mut subscriptions = subscriptions.lock().unwrap();
        subscriptions.push(Vec::new());
        subscriptions.len() - 1
    };
    let connection = connections.get(index).cloned().unwrap_or_default();
    let mut left = connection.subscribed.len();
    while let Some(Ok(message)) = socket.next().await {
        let Message::Text(text) = message else {
            continue;
        };
        let request: Value = serde_json::from_str(&text).unwrap();
        let subscription = request["subscription"].clone();
        // A ping needs no answer in a test this short.
        let Some(kind) = subscription["type"].as_str() else {
            continue;
        };
        subscriptions.lock().unwrap()[index].push(subscription.clone());
        let recorded = connection.subscribed.iter().find(|(name, _)| name == kind);
        left -= 1;
        for (index, message) in recorded?.1.iter().enumerate() {
            // Everything after the last answer was live.
            if left == 0 && index == 1 && first == First::History {
                wait_for_history(&requests, asked).await;
            }
            socket.send(Message::text(message.clone())).await.ok()?;
        }
        if left == 0 && connection.cut {
            wait_for_history(&requests, asked).await;
            return None;
        }
    }
    pending().await
}

/// Until a feed has read about fills and orders, in three questions after those
/// that were `asked` before.
async fn wait_for_history(requests: &Log<Value>, asked: usize) {
    while requests.lock().unwrap().len() < asked + 3 {
        sleep(Duration::from_millis(5)).await;
    }
    sleep(MOMENT * 2).await;
}
