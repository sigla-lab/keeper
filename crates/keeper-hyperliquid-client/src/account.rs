//! What Hyperliquid says about an account when it is asked, as opposed to what it
//! reports by itself.
use crate::event::{OrderUpdate, cloid, decimal, side};
use keeper_events::{Side, Timestamp};
use keeper_hyperliquid::{Address, Cloid};
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, de::Error};

/// The perpetual side of an account.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountState {
    /// The time of the block this is from.
    pub time: Timestamp,
    /// USDC that nothing is using as margin. Without meaning if the account has
    /// [one balance for everything](FundsMode::Unified).
    #[serde(deserialize_with = "decimal")]
    pub withdrawable: Decimal,
    #[serde(rename = "assetPositions", deserialize_with = "positions")]
    pub positions: Vec<Position>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Position {
    #[serde(rename = "coin")]
    pub market: String,
    /// Negative for short.
    #[serde(rename = "szi", deserialize_with = "decimal")]
    pub size: Decimal,
    #[serde(rename = "entryPx", deserialize_with = "decimal")]
    pub entry_price: Decimal,
    pub leverage: Leverage,
}

fn positions<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<Position>, D::Error> {
    #[derive(Deserialize)]
    struct Raw {
        position: Position,
    }
    let raw = Vec::<Raw>::deserialize(deserializer)?;
    Ok(raw.into_iter().map(|raw| raw.position).collect())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Leverage {
    /// The position has margin of its own. Otherwise it shares that of the
    /// account.
    pub is_isolated: bool,
    pub value: u32,
}

impl<'de> Deserialize<'de> for Leverage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            r#type: Mode,
            value: u32,
        }
        #[derive(PartialEq, Eq, Deserialize)]
        #[serde(rename_all = "camelCase")]
        enum Mode {
            Cross,
            Isolated,
        }
        let raw = Raw::deserialize(deserializer)?;
        Ok(Self {
            is_isolated: raw.r#type == Mode::Isolated,
            value: raw.value,
        })
    }
}

/// Where an account keeps its USDC. See
/// <https://hyperliquid.gitbook.io/hyperliquid-docs/trading/account-abstraction-modes>.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FundsMode {
    /// Spot and perpetuals have a balance each.
    Separate,
    /// There is one balance, on the spot side.
    Unified,
    /// Any other mode, by Hyperliquid's name for it.
    Other(String),
}

impl From<String> for FundsMode {
    fn from(name: String) -> Self {
        match name.as_str() {
            "default" | "disabled" => Self::Separate,
            "unifiedAccount" => Self::Unified,
            _ => Self::Other(name),
        }
    }
}

#[derive(Deserialize)]
pub(crate) struct SpotState {
    balances: Vec<Balance>,
}

#[derive(Deserialize)]
struct Balance {
    token: u32,
    #[serde(deserialize_with = "decimal")]
    total: Decimal,
    #[serde(deserialize_with = "decimal")]
    hold: Decimal,
}

impl SpotState {
    pub fn free_usdc(&self) -> Decimal {
        // The names of tokens are not unique, their numbers are. USDC has 0.
        self.balances
            .iter()
            .find(|balance| balance.token == 0)
            .map_or(Decimal::ZERO, |usdc| usdc.total - usdc.hold)
    }
}

/// An order that rests or waits for its trigger price.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct OpenOrder {
    #[serde(rename = "oid")]
    pub order_id: u64,
    #[serde(default, deserialize_with = "cloid")]
    pub cloid: Option<Cloid>,
    #[serde(rename = "coin")]
    pub market: String,
    #[serde(deserialize_with = "side")]
    pub side: Side,
    #[serde(rename = "sz", deserialize_with = "decimal")]
    pub remaining_size: Decimal,
    #[serde(rename = "limitPx", deserialize_with = "decimal")]
    pub limit_price: Decimal,
}

/// An order as it was when it last changed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OrderState {
    /// The status and its detail. The size in this response can be stale.
    /// Use the open orders list for the actual remainder.
    pub update: OrderUpdate,
    pub limit_price: Decimal,
    /// The size it was placed with, or was given when it was last modified.
    pub original_size: Decimal,
}

impl<'de> Deserialize<'de> for OrderState {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            order: Terms,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Terms {
            #[serde(deserialize_with = "decimal")]
            limit_px: Decimal,
            #[serde(deserialize_with = "decimal")]
            orig_sz: Decimal,
        }
        let value = serde_json::Value::deserialize(deserializer)?;
        let Raw { order } = Raw::deserialize(&value).map_err(D::Error::custom)?;
        Ok(Self {
            update: OrderUpdate::deserialize(value).map_err(D::Error::custom)?,
            limit_price: order.limit_px,
            original_size: order.orig_sz,
        })
    }
}

/// What an address is to Hyperliquid.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Role {
    /// Signs for this account.
    Agent { user: Address },
    /// Anything else, by Hyperliquid's name for it. `missing` is what it says about
    /// an address it has never seen.
    Other(String),
}

impl<'de> Deserialize<'de> for Role {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Raw {
            role: String,
            #[serde(default)]
            data: serde_json::Value,
        }
        let raw = Raw::deserialize(deserializer)?;
        if raw.role != "agent" {
            return Ok(Self::Other(raw.role));
        }
        let user = raw.data["user"].as_str().unwrap_or_default().parse();
        Ok(Self::Agent {
            user: user.map_err(D::Error::custom)?,
        })
    }
}

/// How many actions Hyperliquid still takes from an account and its agents before
/// it slows them down. It counts since the first one, and trading raises the limit:
/// <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/rate-limits-and-user-limits>.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub struct RequestLimit {
    #[serde(rename = "nRequestsUsed")]
    pub used: u64,
    #[serde(rename = "nRequestsCap")]
    pub cap: u64,
    /// Reserved and not used yet.
    #[serde(rename = "nRequestsSurplus", default)]
    pub surplus: u64,
}

impl RequestLimit {
    #[must_use]
    pub const fn left(&self) -> u64 {
        self.cap
            .saturating_add(self.surplus)
            .saturating_sub(self.used)
    }
}

/// An agent that an account has approved under a name.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NamedAgent {
    pub name: String,
    #[serde(deserialize_with = "address")]
    pub address: Address,
    /// Hyperliquid goes on listing it for a while after that.
    #[serde(default)]
    pub valid_until: Option<Timestamp>,
}

fn address<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Address, D::Error> {
    String::deserialize(deserializer)?
        .parse()
        .map_err(D::Error::custom)
}

/// A perpetual.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Market {
    /// The number that actions name it by.
    #[serde(skip)]
    pub asset: u32,
    pub name: String,
    #[serde(rename = "szDecimals")]
    pub size_decimals: u32,
    pub max_leverage: u32,
    #[serde(default)]
    pub is_delisted: bool,
}

#[cfg(test)]
mod tests {
    //! What testnet answered on 2026-12-26, for throwaway accounts.
    use super::*;

    fn read<T: for<'de> Deserialize<'de>>(json: &str) -> T {
        serde_json::from_str(json).unwrap()
    }

    fn number(text: &str) -> Decimal {
        text.parse().unwrap()
    }

    const ORDER: &str = r#"{"coin":"BTC","side":"B","limitPx":"39260.0","sz":"0.00029","oid":67850039891,"timestamp":1798282245523,"triggerCondition":"N/A","isTrigger":false,"triggerPx":"0.0","children":[],"isPositionTpsl":false,"reduceOnly":false,"orderType":"Limit","origSz":"0.00029","tif":"Gtc","cloid":"0x858a689e28cdfb85acf267858b394659"}"#;

    /// The documentation does not list `cloid` here.
    #[test]
    fn open_orders_have_their_client_order_id() {
        let order: OpenOrder = read(ORDER);
        let cloid = "0x858a689e28cdfb85acf267858b394659".parse().unwrap();
        assert_eq!(order.cloid, Some(cloid));
        assert_eq!(order.side, Side::Buy);
        assert_eq!(order.remaining_size, number("0.00029"));

        let state: OrderState = read(&format!(
            r#"{{"order":{ORDER},"status":"open","statusTimestamp":1798282245523}}"#
        ));
        assert_eq!(state.update.cloid, Some(cloid));
        assert_eq!(state.limit_price, number("39260"));
        assert_eq!(state.original_size, number("0.00029"));
    }

    #[test]
    fn roles_tell_whom_an_agent_signs_for() {
        let agent =
            r#"{"role":"agent","data":{"user":"0x25c0d7c1ca9536463a694b117d05a6b77a669161"}}"#;
        let user = "0x25c0d7c1ca9536463a694b117d05a6b77a669161"
            .parse()
            .unwrap();
        assert_eq!(read::<Role>(agent), Role::Agent { user });
        for other in ["user", "missing"] {
            let role: Role = read(&format!(r#"{{"role":"{other}"}}"#));
            assert_eq!(role, Role::Other(other.into()));
        }
    }

    #[test]
    fn requests_that_are_left_include_reserved_ones() {
        // The example in Hyperliquid's documentation.
        let limit: RequestLimit = read(
            r#"{"cumVlm":"2854574.593578","nRequestsUsed":2890,"nRequestsCap":2864574,"nRequestsSurplus":0}"#,
        );
        assert_eq!(limit.left(), 2_861_684);
        let limit: RequestLimit =
            read(r#"{"cumVlm":"0.0","nRequestsUsed":10007,"nRequestsCap":10000}"#);
        assert_eq!(limit.left(), 0);
        let reserved = RequestLimit {
            used: 0,
            cap: 10_000,
            surplus: 50,
        };
        assert_eq!(reserved.left(), 10_050);
    }

    #[test]
    fn named_agents_say_until_when() {
        let agents: Vec<NamedAgent> = read(
            r#"[{"name":"sigla-keeperd","address":"0x2ec2d5da253bd2ad74b06df41ab2782e9442f14b","validUntil":1798371099607}]"#,
        );
        let address = "0x2ec2d5da253bd2ad74b06df41ab2782e9442f14b"
            .parse()
            .unwrap();
        let expected = NamedAgent {
            name: "sigla-keeperd".into(),
            address,
            valid_until: Some(1_798_371_099_607),
        };
        assert_eq!(agents, [expected]);
    }

    #[test]
    fn only_usdc_that_no_order_holds_is_free() {
        let state: SpotState = read(
            r#"{"balances":[{"coin":"USDC","token":0,"total":"100.0","hold":"12.5","entryNtl":"0.0"},{"coin":"USDEEE","token":1295,"total":"7.0","hold":"0.0","entryNtl":"7.0"}]}"#,
        );
        assert_eq!(state.free_usdc(), number("87.5"));
        assert_eq!(
            read::<SpotState>(r#"{"balances":[]}"#).free_usdc(),
            Decimal::ZERO
        );
    }

    #[test]
    fn a_new_account_keeps_its_money_in_two_places() {
        assert_eq!(FundsMode::from("default".to_owned()), FundsMode::Separate);
        assert_eq!(
            FundsMode::from("unifiedAccount".to_owned()),
            FundsMode::Unified
        );
        let other = FundsMode::from("portfolioMargin".to_owned());
        assert_eq!(other, FundsMode::Other("portfolioMargin".into()));
    }

    #[test]
    fn positions_come_with_their_leverage() {
        let state: AccountState = read(
            r#"{"marginSummary":{"accountValue":"98.785682","totalNtlPos":"23.6304","totalRawUsd":"75.155282","totalMarginUsed":"23.607949"},"crossMarginSummary":{"accountValue":"75.177733","totalNtlPos":"0.0","totalRawUsd":"75.177733","totalMarginUsed":"0.0"},"crossMaintenanceMarginUsed":"0.0","withdrawable":"75.177733","assetPositions":[{"type":"oneWay","position":{"coin":"BTC","szi":"0.00048","leverage":{"type":"isolated","value":1,"rawUsd":"-0.022451"},"entryPx":"49238.0","positionValue":"23.6304","unrealizedPnl":"-0.00384","returnOnEquity":"-0.0001624761","liquidationPx":"47.364978903","marginUsed":"23.607949","maxLeverage":40,"cumFunding":{"allTime":"0.0","sinceOpen":"0.0","sinceChange":"0.0"}}}],"time":1798284930784}"#,
        );
        assert_eq!(state.time, 1_798_284_930_784);
        assert_eq!(state.withdrawable, number("75.177733"));
        assert_eq!(
            state.positions,
            [Position {
                market: "BTC".into(),
                size: number("0.00048"),
                entry_price: number("49238"),
                leverage: Leverage {
                    is_isolated: true,
                    value: 1,
                },
            }]
        );
        let cross: Leverage = read(r#"{"type":"cross","value":20}"#);
        assert!(!cross.is_isolated);
    }
}
