//! Isolated maintenance margin and liquidation thresholds.
//! <https://hyperliquid.gitbook.io/hyperliquid-docs/trading/margin-tiers>
//! <https://hyperliquid.gitbook.io/hyperliquid-docs/trading/liquidations>

use keeper_events::Decimal;

use crate::Holding;

pub(super) struct Tier {
    lower: Decimal,
    rate: Decimal,
    deduction: Decimal,
}

impl Tier {
    pub fn single(max_leverage: u32) -> Self {
        Self {
            lower: Decimal::ZERO,
            rate: Decimal::ONE / (Decimal::TWO * Decimal::from(max_leverage)),
            deduction: Decimal::ZERO,
        }
    }

    pub fn table(entries: &[(Decimal, u32)], max: u32) -> Option<Vec<Self>> {
        if entries.first() != Some(&(Decimal::ZERO, max)) || max == 0 {
            return None;
        }
        let mut tiers = vec![Self::single(max)];
        for &(lower, leverage) in &entries[1..] {
            let previous = tiers.last()?;
            if lower <= previous.lower || leverage == 0 {
                return None;
            }
            let mut next = Self::single(leverage);
            if next.rate < previous.rate {
                return None;
            }
            next.lower = lower;
            next.deduction = previous.deduction + lower * (next.rate - previous.rate);
            tiers.push(next);
        }
        Some(tiers)
    }

    pub fn maintenance(tiers: &[Self], notional: Decimal) -> Option<Decimal> {
        let tier = tiers.iter().rev().find(|tier| notional >= tier.lower)?;
        Some(notional * tier.rate - tier.deduction)
    }

    /// Solve for the notional at liquidation. The applicable tier can differ
    /// from the one at entry. Use the unrounded threshold for comparisons.
    pub fn liquidation_price(
        tiers: &[Self],
        holding: &Holding,
        collateral: Decimal,
    ) -> Option<Decimal> {
        if holding.size.is_zero() {
            return None;
        }
        let side = if holding.size.is_sign_positive() {
            Decimal::ONE
        } else {
            Decimal::NEGATIVE_ONE
        };
        for tier in tiers.iter().rev() {
            let notional = (holding.cost - side * (collateral + tier.deduction))
                / (Decimal::ONE - side * tier.rate);
            if notional >= tier.lower {
                return Some(notional / holding.size.abs());
            }
        }
        None
    }
}
