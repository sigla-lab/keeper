//! The file with the limits of a deployment.

use std::error::Error;
use std::fs;
use std::path::Path;

use keeper_engine::{Envelope, Hash, Strategy, StrategyVersion};
use keeper_events::Decimal;
use serde::Deserialize;

/// The part of an envelope that does not follow from the strategy and its
/// parameters.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    #[serde(with = "keeper_events::decimal")]
    allocated_usdc: Decimal,
    max_leverage: u32,
    max_open_orders: u32,
    #[serde(with = "keeper_events::decimal")]
    max_drawdown_percent: Decimal,
}

/// `params` has to be complete.
pub fn read_envelope(
    path: &Path,
    strategy: &Strategy,
    params: &str,
) -> Result<Envelope, Box<dyn Error>> {
    let limits: File = serde_json::from_str(&read(path)?).map_err(|error| named(path, &error))?;
    let markets = strategy.manifest().declared(params)?.markets;
    Ok(Envelope {
        strategy: StrategyVersion::of(strategy),
        markets: markets.into_iter().map(|entry| entry.market).collect(),
        allocated_usdc: limits.allocated_usdc,
        max_leverage: limits.max_leverage,
        max_open_orders: limits.max_open_orders,
        max_drawdown_percent: limits.max_drawdown_percent,
        params_hash: Hash::of(params.as_bytes()),
    })
}

/// Reads a text file. The error says which one.
pub fn read(path: &Path) -> Result<String, String> {
    fs::read_to_string(path).map_err(|error| named(path, &error))
}

pub fn named(path: &Path, error: &dyn Error) -> String {
    format!("{}: {error}", path.display())
}
