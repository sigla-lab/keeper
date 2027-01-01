use crate::{
    account::{
        AccountState, FundsMode, Leverage, Market, NamedAgent, OpenOrder, OrderState, RequestLimit,
        Role, SpotState,
    },
    event::{Fill, OrderUpdate, TwapFill, WireCandle, WireFunding, decimal},
    limiter::{Limiter, Priority, Reservation},
    transport::{PostError, Transport},
};
use keeper_events::{Candle, CandleInterval, Funding, Timestamp};
use keeper_hyperliquid::{
    Action, Address, ExchangeError, Network, OidOrCloid, SignedRequest, Status,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{fmt, io, sync::Arc, time::Duration};
use tokio::{sync::Semaphore, time::Instant};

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

/// See [`Client::time`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServerTime {
    /// In milliseconds.
    pub time: Timestamp,
    /// From when the question was sent until the answer was here. The time spent
    /// waiting for a turn is not part of it.
    pub round_trip: Duration,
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
    ) -> Result<Option<OrderState>, ReadError> {
        #[derive(Deserialize)]
        #[serde(tag = "status", content = "order", rename_all = "camelCase")]
        enum Answer {
            Order(OrderState),
            UnknownOid,
        }
        let request = InfoRequest::OrderStatus { user, oid: order };
        Ok(match self.0.ask(LIGHT, &request).await? {
            Answer::Order(state) => Some(state),
            Answer::UnknownOid => None,
        })
    }

    /// The time at Hyperliquid. It is that of the latest block this server has, so
    /// it runs a second or two behind.
    pub async fn time(&self) -> Result<ServerTime, ReadError> {
        #[derive(Deserialize)]
        struct Answer {
            time: Timestamp,
        }
        let request = InfoRequest::ExchangeStatus;
        let (answer, round_trip): (Answer, _) = self.0.timed(LIGHT, &request).await?;
        Ok(ServerTime {
            time: answer.time,
            round_trip,
        })
    }

    /// Perpetual positions and what is free on that side of the account.
    pub async fn account_state(&self, user: Address) -> Result<AccountState, ReadError> {
        self.0
            .ask(LIGHT, &InfoRequest::ClearinghouseState { user })
            .await
    }

    /// USDC on the spot side that no order holds.
    pub async fn spot_usdc(&self, user: Address) -> Result<Decimal, ReadError> {
        let request = InfoRequest::SpotClearinghouseState { user };
        let state: SpotState = self.0.ask(LIGHT, &request).await?;
        Ok(state.free_usdc())
    }

    /// Whether the spot and the perpetual side share their USDC.
    pub async fn funds_mode(&self, user: Address) -> Result<FundsMode, ReadError> {
        let mode: String = self
            .0
            .ask(HEAVY, &InfoRequest::UserAbstraction { user })
            .await?;
        Ok(mode.into())
    }

    /// The book, including orders waiting for a trigger. Use it for membership
    /// and remaining size. An order status can still say open after cancellation
    /// and can report the original size after a partial fill.
    pub async fn open_orders(&self, user: Address) -> Result<Vec<OpenOrder>, ReadError> {
        self.0.ask(HEAVY, &InfoRequest::OpenOrders { user }).await
    }

    /// How many actions the account has left.
    pub async fn request_limit(&self, user: Address) -> Result<RequestLimit, ReadError> {
        self.0
            .ask(HEAVY, &InfoRequest::UserRateLimit { user })
            .await
    }

    /// Leverage and margin mode that the next position in `coin` gets.
    pub async fn leverage(&self, user: Address, coin: &str) -> Result<Leverage, ReadError> {
        #[derive(Deserialize)]
        struct Answer {
            leverage: Leverage,
        }
        let request = InfoRequest::ActiveAssetData { user, coin };
        let answer: Answer = self.0.ask(HEAVY, &request).await?;
        Ok(answer.leverage)
    }

    /// The mark price of a market, as the account `user` would be shown it.
    pub async fn mark_price(&self, user: Address, coin: &str) -> Result<Decimal, ReadError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Answer {
            #[serde(deserialize_with = "decimal")]
            mark_px: Decimal,
        }
        let request = InfoRequest::ActiveAssetData { user, coin };
        let answer: Answer = self.0.ask(HEAVY, &request).await?;
        Ok(answer.mark_px)
    }

    /// The highest fee `user` has approved for `builder`, in tenths of a basis
    /// point. 0 if there is no approval.
    pub async fn max_builder_fee(&self, user: Address, builder: Address) -> Result<u32, ReadError> {
        let request = InfoRequest::MaxBuilderFee { user, builder };
        self.0.ask(HEAVY, &request).await
    }

    /// What Hyperliquid takes an address for.
    pub async fn role(&self, user: Address) -> Result<Role, ReadError> {
        self.0.ask(60, &InfoRequest::UserRole { user }).await
    }

    /// The agents of `user` that have a name. The documentation does not mention this
    /// question; Hyperliquid's own SDK asks it:
    /// <https://github.com/hyperliquid-dex/hyperliquid-python-sdk/blob/master/hyperliquid/info.py>.
    pub async fn named_agents(&self, user: Address) -> Result<Vec<NamedAgent>, ReadError> {
        self.0.ask(HEAVY, &InfoRequest::ExtraAgents { user }).await
    }

    /// All perpetuals, delisted ones as well.
    pub async fn markets(&self) -> Result<Vec<Market>, ReadError> {
        self.0.markets().await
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
    UserFunding {
        user: Address,
        start_time: Timestamp,
    },
    HistoricalOrders {
        user: Address,
    },
    Meta,
    ExchangeStatus,
    ClearinghouseState {
        user: Address,
    },
    SpotClearinghouseState {
        user: Address,
    },
    UserAbstraction {
        user: Address,
    },
    OpenOrders {
        user: Address,
    },
    UserRateLimit {
        user: Address,
    },
    ActiveAssetData {
        user: Address,
        coin: &'a str,
    },
    MaxBuilderFee {
        user: Address,
        builder: Address,
    },
    UserRole {
        user: Address,
    },
    ExtraAgents {
        user: Address,
    },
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

/// The weights of questions; see [`action_weight`] for where they are from.
const LIGHT: u32 = 2;
const HEAVY: u32 = 20;

/// The most that one answer to a question about fills or orders holds.
pub(crate) const PAGE: usize = 2000;
/// The most that one answer to any other question with a time range holds.
const RANGE_PAGE: usize = 500;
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

    /// One page, oldest first.
    pub async fn funding(
        &self,
        user: Address,
        start_time: Timestamp,
    ) -> Result<Vec<Funding>, ReadError> {
        let request = InfoRequest::UserFunding { user, start_time };
        let payments: Vec<WireFunding> = self
            .list(Priority::Reconcile, &request, RANGE_PAGE, 20)
            .await?;
        Ok(payments.into_iter().map(|payment| payment.0).collect())
    }

    pub async fn markets(&self) -> Result<Vec<Market>, ReadError> {
        #[derive(Deserialize)]
        struct Meta {
            universe: Vec<Market>,
        }
        let mut meta: Meta = self.ask(HEAVY, &InfoRequest::Meta).await?;
        for (index, market) in (0..).zip(&mut meta.universe) {
            market.asset = index;
        }
        Ok(meta.universe)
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

    /// A question about the account whose weight does not depend on the answer.
    async fn ask<T: DeserializeOwned>(
        &self,
        weight: u32,
        request: &InfoRequest<'_>,
    ) -> Result<T, ReadError> {
        Ok(self.info(Priority::Reconcile, weight, request).await?.0)
    }

    async fn timed<T: DeserializeOwned>(
        &self,
        weight: u32,
        request: &InfoRequest<'_>,
    ) -> Result<(T, Duration), ReadError> {
        let (answer, _, round_trip) = self
            .info_timed(Priority::Reconcile, weight, request)
            .await?;
        Ok((answer, round_trip))
    }

    async fn info<T: DeserializeOwned>(
        &self,
        priority: Priority,
        weight: u32,
        request: &InfoRequest<'_>,
    ) -> Result<(T, Reservation<'_>), ReadError> {
        let (answer, reservation, _) = self.info_timed(priority, weight, request).await?;
        Ok((answer, reservation))
    }

    /// Waits and asks again, a few times, if Hyperliquid answers that this address
    /// sends too much.
    async fn info_timed<T: DeserializeOwned>(
        &self,
        priority: Priority,
        weight: u32,
        request: &InfoRequest<'_>,
    ) -> Result<(T, Reservation<'_>, Duration), ReadError> {
        let request = serde_json::to_string(request).expect("requests hold only encodable types");
        let mut attempts = 0;
        loop {
            attempts += 1;
            let reservation = self.limiter.acquire(priority, weight).await;
            let asked = Instant::now();
            let answer = self.transport.post("/info", request.clone()).await;
            let round_trip = asked.elapsed();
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
                Ok(answer) => Ok((answer, reservation, round_trip)),
                Err(error) => Err(ReadError::Unreadable {
                    reason: error.to_string(),
                    body,
                }),
            };
        }
    }
}
