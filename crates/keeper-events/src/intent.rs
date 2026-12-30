use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::{IntentKey, Timer, TimerId};

/// What a strategy wants done.
///
/// Whoever holds one can rely on the rules of the interface: ordinary sizes, prices and
/// leverage are positive, a [`ModifyOrder`] changes something, and the market
/// and the kind are declared in the manifest. Whether it is *allowed* is for the
/// gate to say.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Intent {
    PlaceOrder(PlaceOrder),
    ModifyOrder(ModifyOrder),
    CancelOrder(CancelOrder),
    SetLeverage(SetLeverage),
    SetTimer(Timer),
    CancelTimer(TimerId),
    Log(LogEntry),
    Notify(Notification),
}

/// The kinds of [`Intent`], by the names a manifest declares them with.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum IntentKind {
    PlaceOrder,
    ModifyOrder,
    CancelOrder,
    SetLeverage,
    SetTimer,
    CancelTimer,
    Log,
    Notify,
}

impl Intent {
    #[must_use]
    pub const fn kind(&self) -> IntentKind {
        match self {
            Self::PlaceOrder(_) => IntentKind::PlaceOrder,
            Self::ModifyOrder(_) => IntentKind::ModifyOrder,
            Self::CancelOrder(_) => IntentKind::CancelOrder,
            Self::SetLeverage(_) => IntentKind::SetLeverage,
            Self::SetTimer(_) => IntentKind::SetTimer,
            Self::CancelTimer(_) => IntentKind::CancelTimer,
            Self::Log(_) => IntentKind::Log,
            Self::Notify(_) => IntentKind::Notify,
        }
    }

    /// The key of a write. The other kinds have none, and get no
    /// [`IntentResult`](crate::IntentResult).
    #[must_use]
    pub const fn key(&self) -> Option<&IntentKey> {
        match self {
            Self::PlaceOrder(order) => Some(&order.key),
            Self::ModifyOrder(change) => Some(&change.key),
            Self::CancelOrder(cancel) => Some(&cancel.key),
            Self::SetLeverage(leverage) => Some(&leverage.key),
            Self::SetTimer(_) | Self::CancelTimer(_) | Self::Log(_) | Self::Notify(_) => None,
        }
    }

    /// Whether carrying it out can be noticed outside this program. Such an
    /// intent must be on disk first.
    #[must_use]
    pub const fn is_outward(&self) -> bool {
        match self {
            Self::PlaceOrder(_)
            | Self::ModifyOrder(_)
            | Self::CancelOrder(_)
            | Self::SetLeverage(_)
            | Self::Notify(_) => true,
            Self::SetTimer(_) | Self::CancelTimer(_) | Self::Log(_) => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlaceOrder {
    pub key: IntentKey,
    pub market: String,
    pub side: Side,
    #[serde(with = "crate::decimal")]
    pub size: Decimal,
    pub kind: OrderKind,
    pub reduce_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attached_stop: Option<AttachedStop>,
}

impl PlaceOrder {
    /// The keys reserved together by this placement.
    pub fn order_keys(&self) -> impl Iterator<Item = &IntentKey> {
        std::iter::once(&self.key).chain(self.attached_stop.iter().map(|stop| &stop.key))
    }

    /// The stop has its own key and the original size, even after a partial fill.
    #[must_use]
    pub fn attached_order(&self) -> Option<Self> {
        let stop = self.attached_stop.as_ref()?;
        Some(Self {
            key: stop.key.clone(),
            market: self.market.clone(),
            side: match self.side {
                Side::Buy => Side::Sell,
                Side::Sell => Side::Buy,
            },
            size: self.size,
            kind: OrderKind::Trigger(TriggerOrder {
                trigger_price: stop.trigger_price,
                direction: TriggerDirection::StopLoss,
                position_level: false,
                limit_price: None,
            }),
            reduce_only: true,
            attached_stop: None,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AttachedStop {
    pub key: IntentKey,
    #[serde(with = "crate::decimal")]
    pub trigger_price: Decimal,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Side {
    Buy,
    Sell,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum OrderKind {
    Limit(LimitOrder),
    Trigger(TriggerOrder),
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitOrder {
    #[serde(with = "crate::decimal")]
    pub price: Decimal,
    pub time_in_force: TimeInForce,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TimeInForce {
    /// Rests until filled or cancelled.
    Gtc,
    /// Fills at once as far as it can; the rest is cancelled.
    Ioc,
    /// Only ever rests: refused if it would match at once.
    Alo,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TriggerOrder {
    #[serde(with = "crate::decimal")]
    pub trigger_price: Decimal,
    pub direction: TriggerDirection,
    /// Close the position at trigger time. The order size is zero.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub position_level: bool,
    /// Worst acceptable price once triggered. `None` sends a market order.
    #[serde(default, with = "crate::decimal::option")]
    pub limit_price: Option<Decimal>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TriggerDirection {
    TakeProfit,
    StopLoss,
}

/// A field that is `None` stays as it is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModifyOrder {
    pub key: IntentKey,
    /// The key of the [`PlaceOrder`] that created the order.
    pub order: IntentKey,
    /// Size still to be filled from now on.
    #[serde(default, with = "crate::decimal::option")]
    pub size: Option<Decimal>,
    #[serde(default, with = "crate::decimal::option")]
    pub limit_price: Option<Decimal>,
    /// Only for a trigger order.
    #[serde(default, with = "crate::decimal::option")]
    pub trigger_price: Option<Decimal>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CancelOrder {
    pub key: IntentKey,
    /// The key of the [`PlaceOrder`] that created the order.
    pub order: IntentKey,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SetLeverage {
    pub key: IntentKey,
    pub market: String,
    pub leverage: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogEntry {
    pub level: LogLevel,
    pub message: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Notification {
    pub title: String,
    pub body: String,
}
