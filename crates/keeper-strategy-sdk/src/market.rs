//! Rounding to what Hyperliquid accepts. The engine does not round, and refuses
//! an order that is off the grid.
//!
//! <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/tick-and-lot-size>

use rust_decimal::{Decimal, RoundingStrategy};

use crate::strategy::MarketClass;

const SIGNIFICANT_FIGURES: i64 = 5;

/// The largest valid size that is not above `size`. Can be zero.
#[must_use]
pub fn floor_size(size: Decimal, size_decimals: u32) -> Decimal {
    size.round_dp_with_strategy(size_decimals, RoundingStrategy::ToNegativeInfinity)
}

/// The largest valid price that is not above `price`. Can be zero.
///
/// A price has at most five significant figures and at most 6 decimals (8 for
/// spot) less those of the size. A whole number is always valid.
#[must_use]
pub fn floor_price(price: Decimal, class: MarketClass, size_decimals: u32) -> Decimal {
    round_price(
        price,
        class,
        size_decimals,
        RoundingStrategy::ToNegativeInfinity,
    )
}

/// The smallest valid price at or above a positive sell limit.
#[must_use]
pub fn ceil_price(price: Decimal, class: MarketClass, size_decimals: u32) -> Decimal {
    round_price(
        price,
        class,
        size_decimals,
        RoundingStrategy::ToPositiveInfinity,
    )
}

fn round_price(
    price: Decimal,
    class: MarketClass,
    size_decimals: u32,
    rounding: RoundingStrategy,
) -> Decimal {
    if price <= Decimal::ZERO {
        return Decimal::ZERO;
    }
    let max_decimals: u32 = match class {
        MarketClass::Perp => 6,
        MarketClass::Spot => 8,
    };
    // The place of the first figure: 0 for 1 to 9, 1 for 10 to 99, -1 for 0.1.
    let magnitude = i64::from(price.mantissa().ilog10()) - i64::from(price.scale());
    let figures = (SIGNIFICANT_FIGURES - 1 - magnitude).max(0);
    let decimals = u32::try_from(figures)
        .unwrap_or(u32::MAX)
        .min(max_decimals.saturating_sub(size_decimals));
    price.round_dp_with_strategy(decimals, rounding)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{decimal, decimal_to_text};

    #[test]
    fn prices_follow_the_documented_examples() {
        use MarketClass::{Perp, Spot};
        for (price, class, size_decimals, expected) in [
            // The examples of the documentation: 1234.5 is valid and 1234.56 is
            // not; 0.001234 is valid and 0.0012345 is not; with one size decimal
            // 0.01234 is valid and 0.012345 is not.
            ("1234.5", Perp, 0, "1234.5"),
            ("1234.56", Perp, 0, "1234.5"),
            ("0.001234", Perp, 0, "0.001234"),
            ("0.0012345", Perp, 0, "0.001234"),
            ("0.01234", Perp, 1, "0.01234"),
            ("0.012345", Perp, 1, "0.01234"),
            // Whole numbers may have more than five figures.
            ("123456", Perp, 5, "123456"),
            ("123456.7", Perp, 5, "123456"),
            ("87999.99", Perp, 5, "87999"),
            ("0.0001234567", Spot, 0, "0.00012345"),
            ("9.99999", Perp, 2, "9.9999"),
            ("10", Perp, 2, "10"),
            ("0", Perp, 2, "0"),
        ] {
            let floored = floor_price(decimal(price).unwrap(), class, size_decimals);
            assert_eq!(decimal_to_text(floored), expected, "{price}");
        }
    }

    #[test]
    fn sizes_are_cut_off() {
        for (size, decimals, expected) in [("0.0012399", 5, "0.00123"), ("0.9", 0, "0")] {
            let floored = floor_size(decimal(size).unwrap(), decimals);
            assert_eq!(decimal_to_text(floored), expected);
        }
    }
}
