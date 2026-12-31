use std::fmt;
use std::str::FromStr;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::{IntentKey, Side, TimerId, Timestamp};

/// An event as the log holds it and the strategy sees it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Event {
    /// Position in the deployment's event log.
    pub seq: u64,
    /// When the engine recorded the event. Never goes backwards within a
    /// deployment.
    pub time: Timestamp,
    pub payload: EventPayload,
}

/// What happened.
///
/// Feeding the same thing twice is harmless for everything that comes from
/// Hyperliquid: the engine drops what it already has in the log. Candles have to
/// be fed in order.
///
/// Timers and reconciliation inputs come from the engine itself. Nobody else may feed them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EventPayload {
    Start(Start),
    Stop(StopCause),
    CandleClosed(Candle),
    Quote(Quote),
    IntentResult(IntentResult),
    OrderUpdate(OrderUpdate),
    Fill(Fill),
    Funding(Funding),
    /// A simulated backstop settlement, recorded by the engine alone.
    Liquidation(Liquidation),
    TimerFired(Timer),
    TimerMissed(Timer),
    /// Engine-only input to the optional recovery export, recorded after comparison.
    Reconciled {
        markets: Vec<MarketInfo>,
        armed: Vec<IntentKey>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Start {
    pub cause: StartCause,
    /// Every market of the deployment.
    pub markets: Vec<MarketInfo>,
    /// Open positions in those markets. A market without one is left out.
    pub positions: Vec<Position>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StartCause {
    /// The first event of a new deployment.
    Deployed,
    /// The deployment continues after `Stop(Paused)`.
    Resumed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StopCause {
    /// The deployment may be resumed later.
    Paused,
    /// The deployment is over and will not be resumed.
    Ended,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MarketInfo {
    /// A Hyperliquid coin name exactly as its API spells it.
    pub market: String,
    pub class: MarketClass,
    /// Hyperliquid's `szDecimals`.
    pub size_decimals: u32,
    /// `None` where the market has no leverage.
    #[serde(default)]
    pub max_leverage: Option<u32>,
    /// The mark at start, absent in older replays.
    #[serde(
        default,
        with = "crate::decimal::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub mark_price: Option<Decimal>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MarketClass {
    Perp,
    Spot,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Position {
    pub market: String,
    /// Positive for long, negative for short.
    #[serde(with = "crate::decimal")]
    pub size: Decimal,
    #[serde(with = "crate::decimal")]
    pub entry_price: Decimal,
}

/// A candle that has closed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Candle {
    pub market: String,
    pub interval: CandleInterval,
    pub open_time: Timestamp,
    pub close_time: Timestamp,
    #[serde(with = "crate::decimal")]
    pub open: Decimal,
    #[serde(with = "crate::decimal")]
    pub high: Decimal,
    #[serde(with = "crate::decimal")]
    pub low: Decimal,
    #[serde(with = "crate::decimal")]
    pub close: Decimal,
    /// In units of the coin.
    #[serde(with = "crate::decimal")]
    pub volume: Decimal,
    pub trades: u64,
}

/// The candle lengths Hyperliquid has.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub enum CandleInterval {
    M1,
    M3,
    M5,
    M15,
    M30,
    H1,
    H2,
    H4,
    H8,
    H12,
    D1,
    D3,
    W1,
    /// A calendar month.
    Month1,
}

impl CandleInterval {
    pub const ALL: [Self; 14] = [
        Self::M1,
        Self::M3,
        Self::M5,
        Self::M15,
        Self::M30,
        Self::H1,
        Self::H2,
        Self::H4,
        Self::H8,
        Self::H12,
        Self::D1,
        Self::D3,
        Self::W1,
        Self::Month1,
    ];

    /// The name Hyperliquid's API uses.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::M1 => "1m",
            Self::M3 => "3m",
            Self::M5 => "5m",
            Self::M15 => "15m",
            Self::M30 => "30m",
            Self::H1 => "1h",
            Self::H2 => "2h",
            Self::H4 => "4h",
            Self::H8 => "8h",
            Self::H12 => "12h",
            Self::D1 => "1d",
            Self::D3 => "3d",
            Self::W1 => "1w",
            Self::Month1 => "1M",
        }
    }
}

impl fmt::Display for CandleInterval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<CandleInterval> for String {
    fn from(interval: CandleInterval) -> Self {
        interval.as_str().to_owned()
    }
}

/// Hyperliquid has no candles of this length.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnknownInterval(String);

impl fmt::Display for UnknownInterval {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "there are no candles of {:?}", self.0)
    }
}

impl std::error::Error for UnknownInterval {}

impl FromStr for CandleInterval {
    type Err = UnknownInterval;

    fn from_str(text: &str) -> Result<Self, UnknownInterval> {
        Self::ALL
            .into_iter()
            .find(|interval| interval.as_str() == text)
            .ok_or_else(|| UnknownInterval(text.to_owned()))
    }
}

impl TryFrom<String> for CandleInterval {
    type Error = UnknownInterval;

    fn try_from(text: String) -> Result<Self, UnknownInterval> {
        text.parse()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Quote {
    pub market: String,
    #[serde(with = "crate::decimal")]
    pub mark_price: Decimal,
    /// `None` while the book has no mid.
    #[serde(default, with = "crate::decimal::option")]
    pub mid_price: Option<Decimal>,
    /// `None` for spot.
    #[serde(default, with = "crate::decimal::option")]
    pub oracle_price: Option<Decimal>,
}

/// The answer to one intent that carries a key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IntentResult {
    pub key: IntentKey,
    pub outcome: IntentOutcome,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IntentOutcome {
    Accepted,
    Rejected(Rejection),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rejection {
    pub by: RejectedBy,
    /// Stable and machine-readable. The list is open.
    pub code: String,
    /// For people.
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum RejectedBy {
    /// Nothing was sent.
    Engine,
    /// Hyperliquid refused it.
    Venue,
}

/// The status of one of the strategy's own orders changed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OrderUpdate {
    /// The key of the `PlaceOrder` that created the order.
    pub order: IntentKey,
    pub market: String,
    pub status: OrderStatus,
    /// Size not filled yet.
    #[serde(with = "crate::decimal")]
    pub remaining_size: Decimal,
    /// Hyperliquid's own name for the status, such as `marginCanceled`.
    pub detail: String,
    /// When Hyperliquid changed the status.
    pub time: Timestamp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OrderStatus {
    /// Resting on the book, or waiting for its trigger price.
    Open,
    /// The trigger price was reached. Not final.
    Triggered,
    /// Final: filled in full.
    Filled,
    /// Final: cancelled with some or all of it unfilled, whoever cancelled it.
    Canceled,
    /// Final: refused by Hyperliquid after it had been accepted.
    Rejected,
}

impl OrderStatus {
    #[must_use]
    pub const fn is_final(self) -> bool {
        match self {
            Self::Open | Self::Triggered => false,
            Self::Filled | Self::Canceled | Self::Rejected => true,
        }
    }
}

/// One of the strategy's own orders traded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Fill {
    /// The key of the `PlaceOrder` that created the order.
    pub order: IntentKey,
    pub market: String,
    pub side: Side,
    #[serde(with = "crate::decimal")]
    pub price: Decimal,
    #[serde(with = "crate::decimal")]
    pub size: Decimal,
    /// Includes the builder fee. Negative for a rebate.
    #[serde(with = "crate::decimal")]
    pub fee: Decimal,
    pub fee_token: String,
    /// Hyperliquid's `closedPnl`.
    #[serde(with = "crate::decimal")]
    pub closed_pnl: Decimal,
    pub liquidity: Liquidity,
    /// Hyperliquid's `tid`.
    pub trade_id: u64,
    /// When the trade happened.
    pub time: Timestamp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Liquidity {
    Maker,
    Taker,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Liquidation {
    pub market: String,
    pub side: Side,
    #[serde(with = "crate::decimal")]
    pub price: Decimal,
    #[serde(with = "crate::decimal")]
    pub size: Decimal,
    #[serde(with = "crate::decimal")]
    pub gross_pnl: Decimal,
    /// Can be negative when the market gaps beyond bankruptcy.
    #[serde(with = "crate::decimal")]
    pub forfeited_margin: Decimal,
    pub trade_id: u64,
    pub time: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Funding {
    pub market: String,
    /// In USDC. Negative when the position paid, positive when it received.
    #[serde(with = "crate::decimal")]
    pub amount: Decimal,
    /// Signed position size the payment was computed on.
    #[serde(with = "crate::decimal")]
    pub position_size: Decimal,
    /// Rate for this payment, as a fraction.
    #[serde(with = "crate::decimal")]
    pub rate: Decimal,
    pub time: Timestamp,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Timer {
    pub id: TimerId,
    /// The time that was asked for, not the time of delivery.
    pub at: Timestamp,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_json_form_keeps_decimals_as_text() {
        let json = r#"{"fill":{"order":"buy-1","market":"BTC","side":"buy","price":"87500.5","size":"0.001","fee":"0.04","fee_token":"USDC","closed_pnl":"0","liquidity":"taker","trade_id":7,"time":1767225600000}}"#;
        let fill: EventPayload = serde_json::from_str(json).unwrap();
        assert_eq!(serde_json::to_string(&fill).unwrap(), json);

        let number = json.replace(r#""87500.5""#, "87500.5");
        assert!(serde_json::from_str::<EventPayload>(&number).is_err());
    }

    #[test]
    fn intervals_use_the_names_of_hyperliquid() {
        for interval in CandleInterval::ALL {
            assert_eq!(interval.as_str().parse(), Ok(interval));
        }
        assert!("2m".parse::<CandleInterval>().is_err());
    }
}
