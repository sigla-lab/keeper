//! What Hyperliquid reports, read into types without floats.
use keeper_events::{Candle, CandleInterval, Funding, Liquidity, OrderStatus, Side, Timestamp};
use keeper_hyperliquid::{Address, Cloid};
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize, de::Error};

/// What a [`Feed`](crate::Feed) delivers.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Event {
    /// Connected. Every fill and order update up to now has been delivered, unless
    /// [`Event::HistoryLost`] came first. Candles may still be catching up.
    Live,
    /// The connection is gone. A new one is on its way, and what happens in the
    /// meantime is delivered before the next [`Event::Live`].
    Down {
        reason: String,
    },
    /// Hyperliquid no longer had everything that happened while there was no
    /// connection. Compare positions and open orders before trading on.
    HistoryLost {
        what: History,
    },
    Fill(Fill),
    OrderUpdate(OrderUpdate),
    /// A candle is over. Sent once per candle, in order, without gaps unless
    /// [`Event::CandlesLost`] comes in between, and never revised.
    ///
    /// Hyperliquid does not announce the end of a candle. It shows only when a
    /// trade opens a later one, which takes a while in a quiet market.
    CandleClosed(Candle),
    /// The mark price of one of [`FeedConfig::prices`](crate::FeedConfig::prices)
    /// changed. It comes without a time, and nothing is made up for after a lost
    /// connection.
    MarkPrice {
        market: String,
        price: Decimal,
    },
    /// So many candles were missed that Hyperliquid no longer had all of them. It
    /// keeps the latest 5000. The next one delivered comes after a gap.
    CandlesLost {
        market: String,
        interval: CandleInterval,
    },
    /// The candles missed before could not be read yet. Newer ones wait for them.
    /// Reading goes on, and this comes again every time it fails.
    CandlesDelayed {
        market: String,
        interval: CandleInterval,
        reason: String,
    },
    /// Hyperliquid does not have this market or does not accept the subscription.
    /// The rest of the feed goes on without it.
    CandlesRefused {
        market: String,
        interval: CandleInterval,
        message: String,
    },
    /// There will be no mark prices of this market. The rest of the feed goes on
    /// without them.
    PricesRefused {
        market: String,
        message: String,
    },
    /// Hyperliquid sent something this version cannot read. It may have been a
    /// fill.
    Unreadable {
        message: String,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum History {
    Fills,
    TwapFills,
    Orders,
}

/// One trade of the account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fill {
    pub order_id: u64,
    /// Not in the official documentation; seen on testnet for every order that
    /// was placed with one.
    pub cloid: Option<Cloid>,
    /// Set for a part of a TWAP order.
    pub twap_id: Option<u64>,
    pub market: String,
    pub side: Side,
    pub price: Decimal,
    pub size: Decimal,
    /// Includes the builder fee. Negative for a rebate.
    pub fee: Decimal,
    pub fee_token: String,
    pub closed_pnl: Decimal,
    pub liquidity: Liquidity,
    /// Unique only together with `market` and `time`.
    pub trade_id: u64,
    pub time: Timestamp,
}

/// The status of one of the account's orders.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrderUpdate {
    pub order_id: u64,
    pub cloid: Option<Cloid>,
    pub market: String,
    /// `None` for a name that was not in the documentation when this was written;
    /// see [`Self::detail`]. Do not take it for final.
    pub status: Option<OrderStatus>,
    /// Size that was not filled yet when the status changed. A partial fill
    /// changes no status, so count from the fills.
    pub remaining_size: Decimal,
    /// Hyperliquid's own name for the status, such as `marginCanceled`.
    pub detail: String,
    /// When Hyperliquid changed the status.
    pub time: Timestamp,
}

// ---- As Hyperliquid writes it ----

/// A message on the WebSocket.
#[derive(Debug, Deserialize)]
#[serde(tag = "channel", content = "data", rename_all = "camelCase")]
pub(crate) enum Message {
    SubscriptionResponse(serde::de::IgnoredAny),
    Error(String),
    Pong,
    UserFills(UserFills),
    UserTwapSliceFills(UserTwapFills),
    OrderUpdates(Vec<OrderUpdate>),
    Candle(WireCandle),
    ActiveAssetCtx(WirePrice),
    /// Anything else, with the reason.
    #[serde(skip)]
    Unreadable(String),
}

#[derive(Debug, Deserialize)]
pub(crate) struct UserFills {
    pub fills: Vec<Fill>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UserTwapFills {
    pub twap_slice_fills: Vec<TwapFill>,
}

/// One funding payment, as `userFunding` lists it.
#[derive(Debug)]
pub(crate) struct WireFunding(pub Funding);

impl<'de> Deserialize<'de> for WireFunding {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            time: Timestamp,
            delta: Delta,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Delta {
            coin: String,
            #[serde(deserialize_with = "decimal")]
            usdc: Decimal,
            #[serde(deserialize_with = "decimal")]
            szi: Decimal,
            #[serde(deserialize_with = "decimal")]
            funding_rate: Decimal,
        }
        let Raw { time, delta } = Raw::deserialize(deserializer)?;
        Ok(Self(Funding {
            market: delta.coin,
            amount: delta.usdc,
            position_size: delta.szi,
            rate: delta.funding_rate,
            time,
        }))
    }
}

/// One message of the channel with the prices of a market.
#[derive(Debug, Deserialize)]
pub(crate) struct WirePrice {
    pub coin: String,
    pub ctx: Prices,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Prices {
    #[serde(deserialize_with = "decimal")]
    pub mark_px: Decimal,
}

/// A [`Candle`] in Hyperliquid's form.
#[derive(Debug, Deserialize)]
pub(crate) struct WireCandle(#[serde(deserialize_with = "candle")] pub Candle);

/// A [`Fill`] in the form that TWAP slices come in.
#[derive(Clone, Debug)]
pub(crate) struct TwapFill(pub Fill);

impl<'de> Deserialize<'de> for TwapFill {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Raw {
            fill: Fill,
            twap_id: u64,
        }
        let Raw { fill, twap_id } = Raw::deserialize(deserializer)?;
        Ok(Self(Fill {
            twap_id: Some(twap_id),
            ..fill
        }))
    }
}

impl<'de> Deserialize<'de> for Fill {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Raw {
            coin: String,
            #[serde(deserialize_with = "decimal")]
            px: Decimal,
            #[serde(deserialize_with = "decimal")]
            sz: Decimal,
            #[serde(deserialize_with = "side")]
            side: Side,
            time: Timestamp,
            #[serde(deserialize_with = "decimal")]
            closed_pnl: Decimal,
            oid: u64,
            crossed: bool,
            #[serde(deserialize_with = "decimal")]
            fee: Decimal,
            fee_token: String,
            tid: u64,
            #[serde(default, deserialize_with = "cloid")]
            cloid: Option<Cloid>,
        }
        let raw = Raw::deserialize(deserializer)?;
        Ok(Self {
            order_id: raw.oid,
            cloid: raw.cloid,
            twap_id: None,
            market: raw.coin,
            side: raw.side,
            price: raw.px,
            size: raw.sz,
            fee: raw.fee,
            fee_token: raw.fee_token,
            closed_pnl: raw.closed_pnl,
            liquidity: if raw.crossed {
                Liquidity::Taker
            } else {
                Liquidity::Maker
            },
            trade_id: raw.tid,
            time: raw.time,
        })
    }
}

impl<'de> Deserialize<'de> for OrderUpdate {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Raw {
            order: RawOrder,
            status: String,
            status_timestamp: Timestamp,
        }
        #[derive(Deserialize)]
        struct RawOrder {
            coin: String,
            #[serde(deserialize_with = "decimal")]
            sz: Decimal,
            oid: u64,
            #[serde(default, deserialize_with = "cloid")]
            cloid: Option<Cloid>,
        }
        let raw = Raw::deserialize(deserializer)?;
        Ok(Self {
            order_id: raw.order.oid,
            cloid: raw.order.cloid,
            market: raw.order.coin,
            status: status(&raw.status),
            remaining_size: raw.order.sz,
            detail: raw.status,
            time: raw.status_timestamp,
        })
    }
}

/// The names are listed at
/// <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/info-endpoint#query-order-status-by-oid-or-cloid>.
fn status(name: &str) -> Option<OrderStatus> {
    Some(match name {
        "open" => OrderStatus::Open,
        "triggered" => OrderStatus::Triggered,
        "filled" => OrderStatus::Filled,
        "canceled" | "scheduledCancel" => OrderStatus::Canceled,
        "rejected" => OrderStatus::Rejected,
        _ if name.ends_with("Canceled") => OrderStatus::Canceled,
        _ if name.ends_with("Rejected") => OrderStatus::Rejected,
        _ => return None,
    })
}

fn candle<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Candle, D::Error> {
    #[derive(Deserialize)]
    struct Raw {
        s: String,
        i: CandleInterval,
        t: Timestamp,
        #[serde(rename = "T")]
        close_time: Timestamp,
        #[serde(deserialize_with = "decimal")]
        o: Decimal,
        #[serde(deserialize_with = "decimal")]
        h: Decimal,
        #[serde(deserialize_with = "decimal")]
        l: Decimal,
        #[serde(deserialize_with = "decimal")]
        c: Decimal,
        #[serde(deserialize_with = "decimal")]
        v: Decimal,
        n: u64,
    }
    let raw = Raw::deserialize(deserializer)?;
    Ok(Candle {
        market: raw.s,
        interval: raw.i,
        open_time: raw.t,
        close_time: raw.close_time,
        open: raw.o,
        high: raw.h,
        low: raw.l,
        close: raw.c,
        volume: raw.v,
        trades: raw.n,
    })
}

pub(crate) fn side<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Side, D::Error> {
    #[derive(Deserialize)]
    enum Raw {
        /// Bid.
        B,
        /// Ask.
        A,
    }
    Ok(match Raw::deserialize(deserializer)? {
        Raw::B => Side::Buy,
        Raw::A => Side::Sell,
    })
}

/// Never rounds: what does not fit is an error.
pub(crate) fn decimal<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Decimal, D::Error> {
    let text = String::deserialize(deserializer)?;
    Decimal::from_str_exact(&text).map_err(D::Error::custom)
}

pub(crate) fn cloid<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<Cloid>, D::Error> {
    Option::<String>::deserialize(deserializer)?
        .map(|text| text.parse().map_err(D::Error::custom))
        .transpose()
}

// ---- Requests ----

/// One subscription on the WebSocket.
#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(crate) enum Subscription {
    UserFills {
        user: Address,
    },
    UserTwapSliceFills {
        user: Address,
    },
    OrderUpdates {
        user: Address,
    },
    Candle {
        coin: String,
        interval: CandleInterval,
    },
    ActiveAssetCtx {
        coin: String,
    },
}
