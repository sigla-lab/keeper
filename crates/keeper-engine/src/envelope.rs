//! The limits a user approves for one deployment.
//!
//! This is `DeploymentEnvelope` of `protocol/proto/sigla/keeper/command/v1`,
//! which says what each field means. The [gate](crate::gate) enforces it.

use std::collections::BTreeSet;

use keeper_events::Decimal;
use serde::{Deserialize, Serialize};

use crate::engine::Refusal;
use crate::host::Strategy;
use crate::package::Hash;

/// One exact version of a strategy. Two versions are the same only if all five
/// fields are.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StrategyVersion {
    pub publisher: String,
    pub id: String,
    pub version: String,
    pub component_hash: Hash,
    pub manifest_hash: Hash,
}

impl StrategyVersion {
    #[must_use]
    pub fn of(strategy: &Strategy) -> Self {
        Self {
            publisher: strategy.manifest.publisher.clone(),
            id: strategy.manifest.id.clone(),
            version: strategy.manifest.version.clone(),
            component_hash: strategy.component_hash,
            manifest_hash: strategy.manifest_hash,
        }
    }
}

/// What the user approved. It never changes during the life of a deployment.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Envelope {
    pub strategy: StrategyVersion,
    /// The only markets it may trade.
    pub markets: Vec<String>,
    /// How much of the account's USDC it may use as margin.
    #[serde(with = "exact")]
    pub allocated_usdc: Decimal,
    /// The highest leverage it may set.
    pub max_leverage: u32,
    /// How many of its orders may be open at a time.
    pub max_open_orders: u32,
    /// How far the equity may fall below its highest value. `30` is 30%.
    #[serde(with = "exact")]
    pub max_drawdown_percent: Decimal,
    /// Hash of the text of the parameters.
    pub params_hash: Hash,
}

impl Envelope {
    /// Whether every value is one that the protocol allows.
    #[must_use]
    pub fn is_valid(&self) -> bool {
        let markets: BTreeSet<_> = self.markets.iter().collect();
        !markets.is_empty()
            && markets.len() == self.markets.len()
            && self.allocated_usdc > Decimal::ZERO
            && self.max_leverage > 0
            && self.max_open_orders > 0
            && self.max_drawdown_percent > Decimal::ZERO
            && self.max_drawdown_percent <= Decimal::ONE_HUNDRED
    }

    /// Whether the user sees the same: numbers count as text, and markets in their
    /// order.
    pub(crate) fn is_same(&self, other: &Self) -> bool {
        let numbers = |envelope: &Self| {
            [envelope.allocated_usdc, envelope.max_drawdown_percent].map(|value| value.to_string())
        };
        self == other && numbers(self) == numbers(other)
    }

    /// Whether this is an envelope for exactly this strategy with these
    /// parameters.
    pub(crate) fn check(&self, strategy: &Strategy, params: &str) -> Result<(), Refusal> {
        let markets: BTreeSet<_> = self.markets.iter().collect();
        if !self.is_valid() {
            return Err(Refusal::InvalidEnvelope);
        }
        if self.strategy != StrategyVersion::of(strategy) {
            return Err(Refusal::StrategyMismatch);
        }
        let declared = strategy
            .manifest
            .declared(params)
            .map_err(|_| Refusal::ParamsMismatch)?;
        let declared: BTreeSet<_> = declared.markets.iter().map(|entry| &entry.market).collect();
        if self.params_hash != Hash::of(params.as_bytes()) || declared != markets {
            return Err(Refusal::ParamsMismatch);
        }
        Ok(())
    }
}

/// Keeps trailing zeros, unlike `keeper_events::decimal`: a command to resume has
/// to repeat the envelope digit for digit.
mod exact {
    use keeper_events::{Decimal, decimal};
    use serde::Serializer;

    pub use decimal::deserialize;

    pub fn serialize<S: Serializer>(value: &Decimal, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_keep_the_digits_the_user_saw() {
        let hash = Hash::of(b"");
        let envelope = Envelope {
            strategy: StrategyVersion {
                publisher: "sigla".into(),
                id: "dca".into(),
                version: "0.1.0".into(),
                component_hash: hash,
                manifest_hash: hash,
            },
            markets: vec!["BTC".into()],
            allocated_usdc: "100.50".parse().unwrap(),
            max_leverage: 1,
            max_open_orders: 1,
            max_drawdown_percent: "30.0".parse().unwrap(),
            params_hash: hash,
        };
        let json = serde_json::to_string(&envelope).unwrap();
        assert!(json.contains(r#""100.50""#), "{json}");
        let read: Envelope = serde_json::from_str(&json).unwrap();
        assert_eq!(read.max_drawdown_percent.to_string(), "30.0");
    }
}
