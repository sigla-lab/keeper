//! Decimals as text, the only form in which they cross a process or sandbox
//! boundary. Use with `#[serde(with = "keeper_events::decimal")]`.

use std::fmt;

use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serializer, de::Error};

/// Not of the form `-?(0|[1-9][0-9]*)(\.[0-9]+)?`, or too long to be held
/// without rounding: a [`Decimal`] has 28 digits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidDecimal(String);

impl fmt::Display for InvalidDecimal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let shown: String = self.0.chars().take(64).collect();
        write!(f, "{shown:?} is not a decimal number")
    }
}

impl std::error::Error for InvalidDecimal {}

/// Reads the text form. Never rounds.
pub fn parse(text: &str) -> Result<Decimal, InvalidDecimal> {
    let invalid = || InvalidDecimal(text.to_owned());
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit());

    let unsigned = text.strip_prefix('-').unwrap_or(text);
    let (whole, fraction) = match unsigned.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (unsigned, None),
    };
    let well_formed =
        digits(whole) && (whole == "0" || !whole.starts_with('0')) && fraction.is_none_or(digits);
    if !well_formed {
        return Err(invalid());
    }
    Decimal::from_str_exact(text).map_err(|_| invalid())
}

/// Writes the shortest text form, so that equal numbers have equal text.
#[must_use]
pub fn text(value: Decimal) -> String {
    value.normalize().to_string()
}

pub fn serialize<S: Serializer>(value: &Decimal, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&text(*value))
}

pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Decimal, D::Error> {
    parse(&String::deserialize(deserializer)?).map_err(D::Error::custom)
}

/// The same for an `Option<Decimal>`. Add `#[serde(default)]` to allow leaving
/// the member out.
pub mod option {
    use super::{Decimal, Deserialize, Deserializer, Error, Serializer};

    pub fn serialize<S: Serializer>(
        value: &Option<Decimal>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(value) => super::serialize(value, serializer),
            None => serializer.serialize_none(),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Decimal>, D::Error> {
        Option::<String>::deserialize(deserializer)?
            .map(|text| super::parse(&text).map_err(D::Error::custom))
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn equal_numbers_have_equal_text() {
        for (input, output) in [
            ("1.50", "1.5"),
            ("100", "100"),
            ("-0.0", "0"),
            ("-2.0", "-2"),
            ("0.00000001", "0.00000001"),
        ] {
            assert_eq!(text(parse(input).unwrap()), output, "{input}");
        }
    }

    #[test]
    fn refuses_what_the_interface_does_not_allow() {
        for bad in [
            "",
            "-",
            "+1",
            "01",
            ".5",
            "5.",
            "1e3",
            "1_000",
            " 1",
            "1.2.3",
            "NaN",
            "٣",
            // Would have to be rounded.
            "0.12345678901234567890123456789012345",
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
    }
}
