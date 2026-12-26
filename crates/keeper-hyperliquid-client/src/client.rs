use crate::{
    event::{Fill, OrderUpdate, TwapFill, WireCandle},
    limiter::{Limiter, Priority, Reservation},
    transport::{PostError, Transport},
};
use keeper_events::{Candle, CandleInterval, Timestamp};
use keeper_hyperliquid::{
    Action, Address, ExchangeError, Network, OidOrCloid, SignedRequest, Status,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{fmt, io, sync::Arc};
use tokio::sync::Semaphore;

/// Where to connect, and how much of Hyperliquid's limits to use.
#[derive(Clone, Debug)]
pub struct Config {
    /// Without a path. Must be `https`, except for a stand-in on this machine.
    pub base_url: String,
    /// Hyperliquid allows 1200 per IP address. The default leaves half of it to
    /// other programs behind the same address.
    pub rest_weight_per_minute: u32,
    /// Hyperliquid allows 10 per IP address. Every [`Feed`](crate::Feed) uses one.
    pub websockets: usize,
}

impl Config {
    pub fn new(network: Network) -> Self {
        let base_url = match network {
            Network::Mainnet => "https://api.hyperliquid.xyz",
            Network::Testnet => "https://api.hyperliquid-testnet.xyz",
        };
        Self {
            base_url: base_url.into(),
            rest_weight_per_minute: 600,
            websockets: 2,
        }
    }
}

/// The one way to Hyperliquid. Clones share the limits, so a program should make
/// one and clone it.
#[derive(Clone)]
pub struct Client(pub(crate) Arc<Inner>);

pub(crate) struct Inner {
    pub transport: Transport,
    pub limiter: Limiter,
    pub websockets: Semaphore,
}

/// Permission to send one action now. See [`Client::turn`].
#[must_use]
pub struct Turn<'a> {
    client: &'a Inner,
    _reservation: Reservation<'a>,
}

/// No order went through because of this request, or it is not known.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendError {
    /// Hyperliquid did not carry out the action.
    Refused(ExchangeError),
    /// There was no connection, so nothing was sent.
    NotSent(String),
    /// The action may have been carried out. Look the order up with
    /// [`Client::order_status`] before doing anything else about it. Until
    /// `expiresAfter` has passed, "not found" may still change.
    Unknown(String),
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(error) => write!(f, "refused: {error}"),
            Self::NotSent(reason) => write!(f, "not sent: {reason}"),
            Self::Unknown(reason) => write!(f, "outcome unknown: {reason}"),
        }
    }
}

impl std::error::Error for SendError {}

impl From<ExchangeError> for SendError {
    fn from(error: ExchangeError) -> Self {
        let refused = match &error {
            // 408 is a timeout, and after a timeout nothing is certain.
            ExchangeError::Http { status, .. } => (400..500).contains(status) && *status != 408,
            ExchangeError::Rejected { .. }
            | ExchangeError::UnknownSigner { .. }
            | ExchangeError::SignatureMismatch { .. } => true,
            _ => false,
        };
        if refused {
            Self::Refused(error)
        } else {
            Self::Unknown(error.to_string())
        }
    }
}

/// A question to Hyperliquid was not answered. Asking again is harmless.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadError {
    /// The body is often plain text or `null` rather than a description.
    Http {
        status: u16,
        body: String,
    },
    Unreadable {
        body: String,
        reason: String,
    },
    Connection(String),
}

impl fmt::Display for ReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Http { status, body } => write!(f, "HTTP {status}: {body}"),
            Self::Unreadable { body, reason } => write!(f, "{reason} in the answer: {body}"),
            Self::Connection(reason) => f.write_str(reason),
        }
    }
}

impl std::error::Error for ReadError {}

impl Client {
    /// Connects to nothing yet. Fails if the TLS settings cannot be made.
    pub fn new(config: &Config) -> io::Result<Self> {
        Self::with_limiter(config, Limiter::new(config.rest_weight_per_minute))
    }

    pub(crate) fn with_limiter(config: &Config, limiter: Limiter) -> io::Result<Self> {
        Ok(Self(Arc::new(Inner {
            transport: Transport::new(&config.base_url)?,
            limiter,
            websockets: Semaphore::new(config.websockets),
        })))
    }

    /// Waits until `action` may be sent; see [`Priority`] for who goes first.
    ///
    /// Sign after this returns, not before: the wait can be long enough for an
    /// `expiresAfter` to pass.
    pub async fn turn(&self, action: &Action) -> Turn<'_> {
        let reservation = self
            .0
            .limiter
            .acquire(Priority::of(action), action_weight(action));
        Turn {
            _reservation: reservation.await,
            client: &self.0,
        }
    }

    /// Looks up an order of `user`, the account and not its agent. `None` if
    /// Hyperliquid does not know the order.
    pub async fn order_status(
        &self,
        user: Address,
        order: OidOrCloid,
    ) -> Result<Option<OrderUpdate>, ReadError> {
        #[derive(Deserialize)]
        #[serde(tag = "status", content = "order", rename_all = "camelCase")]
        enum Answer {
            Order(OrderUpdate),
            UnknownOid,
        }
        let request = InfoRequest::OrderStatus { user, oid: order };
        Ok(
            match self.0.info(Priority::Reconcile, 2, &request).await?.0 {
                Answer::Order(update) => Some(update),
                Answer::UnknownOid => None,
            },
        )
    }
}

impl Turn<'_> {
    /// Sends the action. `Ok` holds one status per order or cancel, and any of
    /// them can be [`Status::Error`].
    pub async fn send(self, request: &SignedRequest) -> Result<Vec<Status>, SendError> {
        let answer = self
            .client
            .transport
            .post("/exchange", request.body().into());
        let (status, body) = answer.await.map_err(|error| match error {
            PostError::NotSent(reason) => SendError::NotSent(reason),
            PostError::NoAnswer(reason) => SendError::Unknown(reason),
        })?;
        if status == 429 {
            self.client.limiter.pause();
        }
        Ok(request.read_response(status, &body)?)
    }
}

/// See <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/rate-limits-and-user-limits>.
fn action_weight(action: &Action) -> u32 {
    let batch = match action {
        Action::Order { orders, .. } => orders.len(),
        Action::Cancel { cancels, .. } => cancels.len(),
        Action::CancelByCloid { cancels, .. } => cancels.len(),
        Action::BatchModify { modifies, .. } => modifies.len(),
        _ => 1,
    };
    1 + count(batch / 40)
}

fn count(items: usize) -> u32 {
    u32::try_from(items).unwrap_or(u32::MAX)
}

#[derive(Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
enum InfoRequest<'a> {
    OrderStatus {
        user: Address,
        oid: OidOrCloid,
    },
    UserFillsByTime {
        user: Address,
        start_time: Timestamp,
    },
    UserTwapSliceFillsByTime {
        user: Address,
        start_time: Timestamp,
    },
    HistoricalOrders {
        user: Address,
    },
    Meta,
    CandleSnapshot {
        req: CandleRange<'a>,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CandleRange<'a> {
    coin: &'a str,
    interval: CandleInterval,
    start_time: Timestamp,
}

/// The most that one answer to a question about fills or orders holds.
pub(crate) const PAGE: usize = 2000;
/// How often to ask a question that is answered with HTTP 429.
const ATTEMPTS: u32 = 4;
/// The most candles that Hyperliquid keeps.
const CANDLES: usize = 5000;

impl Inner {
    /// One page, oldest first.
    pub async fn fills(
        &self,
        user: Address,
        start_time: Timestamp,
    ) -> Result<Vec<Fill>, ReadError> {
        self.list(
            Priority::Reconcile,
            &InfoRequest::UserFillsByTime { user, start_time },
            PAGE,
            20,
        )
        .await
    }

    /// One page, oldest first. [`Self::fills`] leaves these out.
    pub async fn twap_fills(
        &self,
        user: Address,
        start_time: Timestamp,
    ) -> Result<Vec<Fill>, ReadError> {
        let request = InfoRequest::UserTwapSliceFillsByTime { user, start_time };
        let fills: Vec<TwapFill> = self.list(Priority::Reconcile, &request, PAGE, 20).await?;
        Ok(fills.into_iter().map(|fill| fill.0).collect())
    }

    /// The names of all perpetuals.
    pub async fn markets(&self) -> Result<Vec<String>, ReadError> {
        #[derive(Deserialize)]
        struct Meta {
            universe: Vec<Market>,
        }
        #[derive(Deserialize)]
        struct Market {
            name: String,
        }
        let answer = self.info(Priority::Reconcile, 20, &InfoRequest::Meta).await;
        let meta: Meta = answer?.0;
        Ok(meta
            .universe
            .into_iter()
            .map(|market| market.name)
            .collect())
    }

    /// The latest status changes, oldest first. An order has one entry per change.
    pub async fn orders(&self, user: Address) -> Result<Vec<OrderUpdate>, ReadError> {
        let request = InfoRequest::HistoricalOrders { user };
        let mut orders = self.list(Priority::Reconcile, &request, PAGE, 20).await?;
        orders.reverse();
        Ok(orders)
    }

    /// Everything since `start_time`, oldest first. The last one is still open.
    pub async fn candles(
        &self,
        coin: &str,
        interval: CandleInterval,
        start_time: Timestamp,
    ) -> Result<Vec<Candle>, ReadError> {
        let req = CandleRange {
            coin,
            interval,
            start_time,
        };
        let request = InfoRequest::CandleSnapshot { req };
        let candles: Vec<WireCandle> = self
            .list(Priority::MarketData, &request, CANDLES, 60)
            .await?;
        Ok(candles.into_iter().map(|candle| candle.0).collect())
    }

    /// A question whose weight grows with the answer: 20, and 1 more for every
    /// `items_per_weight`. The longest answer is reserved, the rest given back.
    async fn list<T: DeserializeOwned>(
        &self,
        priority: Priority,
        request: &InfoRequest<'_>,
        longest: usize,
        items_per_weight: usize,
    ) -> Result<Vec<T>, ReadError> {
        let weight = |items: usize| 20 + count(items.div_ceil(items_per_weight));
        let (list, reservation): (Vec<T>, _) =
            self.info(priority, weight(longest), request).await?;
        reservation.settle(weight(list.len()));
        Ok(list)
    }

    /// Waits and asks again, a few times, if Hyperliquid answers that this address
    /// sends too much.
    async fn info<T: DeserializeOwned>(
        &self,
        priority: Priority,
        weight: u32,
        request: &InfoRequest<'_>,
    ) -> Result<(T, Reservation<'_>), ReadError> {
        let request = serde_json::to_string(request).expect("requests hold only encodable types");
        let mut attempts = 0;
        loop {
            attempts += 1;
            let reservation = self.limiter.acquire(priority, weight).await;
            let answer = self.transport.post("/info", request.clone()).await;
            let (status, body) = answer.map_err(|error| match error {
                PostError::NotSent(reason) | PostError::NoAnswer(reason) => {
                    ReadError::Connection(reason)
                }
            })?;
            match status {
                200 => {}
                429 => {
                    self.limiter.pause();
                    if attempts < ATTEMPTS {
                        continue;
                    }
                    return Err(ReadError::Http { status, body });
                }
                _ => return Err(ReadError::Http { status, body }),
            }
            return match serde_json::from_str(&body) {
                Ok(answer) => Ok((answer, reservation)),
                Err(error) => Err(ReadError::Unreadable {
                    reason: error.to_string(),
                    body,
                }),
            };
        }
    }
}
