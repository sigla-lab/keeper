use rust_decimal::Decimal;
use serde::{Serialize, Serializer};
use std::{fmt, str::FromStr};

/// A price, size or amount in the one form Hyperliquid accepts: not negative, at
/// most 8 decimals, no exponent and no trailing zeros. A trailing zero in a price
/// is answered with HTTP 422.
///
/// Anything else is an error, never rounded. Whether a price fits an asset's tick
/// size is not checked here, because that depends on the asset:
/// <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/tick-and-lot-size>.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WireDecimal(Decimal);

/// The value cannot be sent to Hyperliquid without changing it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidDecimal;

impl fmt::Display for InvalidDecimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a plain decimal of zero or more with at most 8 decimals")
    }
}

impl std::error::Error for InvalidDecimal {}

impl TryFrom<Decimal> for WireDecimal {
    type Error = InvalidDecimal;

    fn try_from(value: Decimal) -> Result<Self, InvalidDecimal> {
        // Also turns -0 into 0.
        let value = value.normalize();
        if value.is_sign_negative() || value.scale() > 8 {
            return Err(InvalidDecimal);
        }
        Ok(Self(value))
    }
}

impl From<WireDecimal> for Decimal {
    fn from(value: WireDecimal) -> Self {
        value.0
    }
}

impl FromStr for WireDecimal {
    type Err = InvalidDecimal;

    fn from_str(text: &str) -> Result<Self, InvalidDecimal> {
        // `Decimal` also reads "1_000".
        if text.contains('_') {
            return Err(InvalidDecimal);
        }
        // Not `text.parse()`: that silently rounds what does not fit.
        Decimal::from_str_exact(text)
            .map_err(|_| InvalidDecimal)?
            .try_into()
    }
}

impl fmt::Display for WireDecimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

impl Serialize for WireDecimal {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_the_shortest_form() {
        for (input, wire) in [
            ("100.000", "100"),
            ("0.0500", "0.05"),
            ("1000000", "1000000"),
            ("0", "0"),
            ("0.00000001", "0.00000001"),
            ("-0.0", "0"),
            ("00012.30", "12.3"),
        ] {
            let value: WireDecimal = input.parse().unwrap();
            assert_eq!(value.to_string(), wire, "{input}");
        }
    }

    #[test]
    fn rejects_what_it_would_have_to_change() {
        for bad in ["0.000000001", "-1", "1e3", "1_000", "NaN", "", " 1"] {
            assert_eq!(bad.parse::<WireDecimal>(), Err(InvalidDecimal), "{bad}");
        }
    }

    /// The ordinary parser rounds this to 28 digits, which here would pass as "1".
    #[test]
    fn does_not_round_a_long_fraction() {
        let long = "1.00000000000000000000000000000000001";
        let rounded: Decimal = long.parse().unwrap();
        assert_eq!(rounded.normalize().to_string(), "1");
        assert_eq!(long.parse::<WireDecimal>(), Err(InvalidDecimal));
    }
}
