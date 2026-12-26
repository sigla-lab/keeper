//! Hyperliquid hashes an L1 action after decoding it into its own structs, so the
//! order of the fields is part of the signature. The order of declaration here is
//! the order on the wire, both in msgpack and in JSON.
use crate::{Address, Cloid, WireDecimal};
use serde::Serialize;

/// An action signed as a hash of its msgpack encoding. An agent key may sign it.
#[derive(Clone, Debug, Serialize)]
#[serde(
    tag = "type",
    rename_all = "camelCase",
    rename_all_fields = "camelCase"
)]
#[non_exhaustive]
pub enum Action {
    Order {
        orders: Vec<Order>,
        grouping: Grouping,
        #[serde(skip_serializing_if = "Option::is_none")]
        builder: Option<Builder>,
    },
    Cancel {
        cancels: Vec<Cancel>,
        /// Go first in the mempool. Rejected for trigger orders.
        #[serde(rename = "f", skip_serializing_if = "is_false")]
        fast: bool,
    },
    CancelByCloid {
        cancels: Vec<CancelByCloid>,
        /// Go first in the mempool. Rejected for trigger orders.
        #[serde(rename = "f", skip_serializing_if = "is_false")]
        fast: bool,
    },
    /// Replaces an order. The order id changes, the cloid does not.
    Modify {
        #[serde(flatten)]
        modify: Modify,
        /// Place the new order even if the old one could not be canceled. Without
        /// it, a `Gtc` order is turned into `Alo`.
        #[serde(rename = "a", skip_serializing_if = "is_false")]
        always_place: bool,
    },
    BatchModify {
        modifies: Vec<Modify>,
        /// See [`Action::Modify`].
        #[serde(rename = "a", skip_serializing_if = "is_false")]
        always_place: bool,
    },
    UpdateLeverage {
        asset: u32,
        is_cross: bool,
        leverage: u32,
    },
    UpdateIsolatedMargin {
        asset: u32,
        is_buy: bool,
        /// Millionths of a USDC. Negative removes margin.
        #[serde(rename = "ntli")]
        amount: i64,
    },
    TwapOrder {
        twap: Twap,
        /// Not in the official documentation; seen to work on testnet.
        #[serde(rename = "details", skip_serializing_if = "Option::is_none")]
        bounds: Option<TwapBounds>,
    },
    TwapCancel {
        #[serde(rename = "a")]
        asset: u32,
        #[serde(rename = "t")]
        twap_id: u64,
    },
    /// Cancels every open order of the account at `time` (milliseconds). `None`
    /// clears the schedule.
    ScheduleCancel {
        #[serde(skip_serializing_if = "Option::is_none")]
        time: Option<u64>,
    },
    /// Does nothing but use up its nonce. Whatever else was signed with that nonce
    /// and has not arrived yet is refused from then on.
    Noop,
}

/// `f: false` and `a: false` are rejected, so false is written by leaving the
/// field out.
fn is_false(flag: &bool) -> bool {
    !flag
}

impl Action {
    /// How many statuses the answer holds when each item gets its own.
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Order { orders, .. } => orders.len(),
            Self::Cancel { cancels, .. } => cancels.len(),
            Self::CancelByCloid { cancels, .. } => cancels.len(),
            Self::BatchModify { modifies, .. } => modifies.len(),
            _ => 1,
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct Order {
    /// See <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/asset-ids>.
    #[serde(rename = "a")]
    pub asset: u32,
    #[serde(rename = "b")]
    pub is_buy: bool,
    #[serde(rename = "p")]
    pub price: WireDecimal,
    #[serde(rename = "s")]
    pub size: WireDecimal,
    #[serde(rename = "r")]
    pub reduce_only: bool,
    #[serde(rename = "t")]
    pub order_type: OrderType,
    #[serde(rename = "c", skip_serializing_if = "Option::is_none")]
    pub cloid: Option<Cloid>,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum OrderType {
    Limit {
        tif: Tif,
    },
    Trigger {
        is_market: bool,
        #[serde(rename = "triggerPx")]
        trigger_price: WireDecimal,
        tpsl: Tpsl,
    },
}

/// Time in force.
#[derive(Clone, Copy, Debug, Serialize)]
pub enum Tif {
    /// Good until canceled.
    Gtc,
    /// Immediate or cancel.
    Ioc,
    /// Add liquidity only.
    Alo,
    /// What the Hyperliquid web app sends for a market order.
    FrontendMarket,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Tpsl {
    Tp,
    Sl,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Grouping {
    Na,
    NormalTpsl,
    PositionTpsl,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Builder {
    #[serde(rename = "b")]
    pub address: Address,
    /// Tenths of a basis point.
    #[serde(rename = "f")]
    pub fee: u32,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Cancel {
    #[serde(rename = "a")]
    pub asset: u32,
    #[serde(rename = "o")]
    pub oid: u64,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct CancelByCloid {
    pub asset: u32,
    pub cloid: Cloid,
}

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(untagged)]
pub enum OidOrCloid {
    Oid(u64),
    Cloid(Cloid),
}

#[derive(Clone, Debug, Serialize)]
pub struct Modify {
    pub oid: OidOrCloid,
    pub order: Order,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Twap {
    #[serde(rename = "a")]
    pub asset: u32,
    #[serde(rename = "b")]
    pub is_buy: bool,
    #[serde(rename = "s")]
    pub size: WireDecimal,
    #[serde(rename = "r")]
    pub reduce_only: bool,
    #[serde(rename = "m")]
    pub minutes: u32,
    #[serde(rename = "t")]
    pub randomize: bool,
}

/// Both keys are always sent; a missing one is `null`.
#[derive(Clone, Copy, Debug, Serialize)]
pub struct TwapBounds {
    #[serde(rename = "t")]
    pub trigger: Option<TwapTrigger>,
    /// Seen on testnet: a buy stops once the price is above this. Not tested for a
    /// sell.
    #[serde(rename = "s")]
    pub stop_price: Option<WireDecimal>,
}

#[derive(Clone, Copy, Debug, Serialize)]
pub struct TwapTrigger {
    #[serde(rename = "p")]
    pub price: WireDecimal,
    /// Start when the price is above `price` rather than below it.
    #[serde(rename = "a")]
    pub above: bool,
}

/// An action signed as readable EIP-712 data. Only the account's own key may sign
/// it; an agent key cannot.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub enum UserAction {
    /// Lets `agent` sign L1 actions for the account. A name may end in
    /// ` valid_until <milliseconds>`. An address that was approved before is
    /// refused, so every approval needs a new key.
    ApproveAgent {
        agent: Address,
        name: Option<String>,
    },
    ApproveBuilderFee {
        builder: Address,
        /// 0.05 means 0.05%.
        max_fee_percent: WireDecimal,
    },
    /// Sends USDC to another account.
    UsdSend {
        destination: Address,
        amount: WireDecimal,
    },
    /// Moves USDC between the account's spot and perpetual balances.
    UsdClassTransfer { amount: WireDecimal, to_perp: bool },
}
