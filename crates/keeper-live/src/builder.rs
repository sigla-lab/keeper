//! The builder fee: what Keeper earns on an order, on top of Hyperliquid's own fee.
//! See <https://hyperliquid.gitbook.io/hyperliquid-docs/trading/builder-codes>.
//!
//! The address and the rates are part of the program, where everybody can read them
//! and see what a release charges. Nothing sets them from outside. The user has the
//! last word: Hyperliquid accepts no fee above the maximum the account approved,
//! and an approval can be taken back at any time. Without one, Keeper trades
//! without a fee.

use keeper_engine::manifest::FeeTier;
use keeper_hyperliquid::{Address, Builder, HexBytes, Network};

/// Who receives the fee. `None` where none is set yet.
#[must_use]
pub const fn address(network: Network) -> Option<Address> {
    match network {
        Network::Mainnet => None,
        Network::Testnet => Some(HexBytes([
            0x19, 0x24, 0xb8, 0x56, 0x1e, 0xef, 0x20, 0xe7, 0x0e, 0xde, 0x62, 0x8a, 0x29, 0x61,
            0x75, 0xd3, 0x58, 0xbe, 0x80, 0xe5,
        ])),
    }
}

/// In tenths of a basis point, so 50 is 0.05%. `None` for a tier whose rate is not
/// decided yet. Strategies with such a tier cannot be started.
#[must_use]
pub const fn rate(tier: FeeTier) -> Option<u32> {
    match tier {
        FeeTier::Standard => Some(50),
        FeeTier::Reduced => None,
    }
}

/// What goes into an order: the rate of the tier, but never more than `approved`.
pub(crate) fn of_order(network: Network, tier: FeeTier, approved: u32) -> Option<Builder> {
    let fee = rate(tier)?.min(approved);
    let address = address(network)?;
    (fee > 0).then_some(Builder { address, fee })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_more_than_the_tier_and_never_more_than_approved() {
        let fee = |approved| {
            of_order(Network::Testnet, FeeTier::Standard, approved).map(|builder| builder.fee)
        };
        assert_eq!(fee(100), Some(50));
        assert_eq!(fee(50), Some(50));
        assert_eq!(fee(10), Some(10));
        assert_eq!(fee(0), None, "an order with a fee of 0 would be refused");
        assert!(of_order(Network::Mainnet, FeeTier::Standard, 100).is_none());
    }
}
