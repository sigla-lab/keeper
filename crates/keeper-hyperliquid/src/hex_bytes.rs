use serde::{Serialize, Serializer};
use std::{fmt, str::FromStr};

/// Bytes that are written as lowercase hex with a `0x` prefix.
///
/// Always lowercase: Hyperliquid hashes addresses in lowercase, so signing a
/// checksummed address yields a signature it cannot match.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct HexBytes<const N: usize>(pub [u8; N]);

/// An account, agent, vault or builder address.
pub type Address = HexBytes<20>;

/// A client order id: 128 bits chosen by the sender.
pub type Cloid = HexBytes<16>;

/// The text is not `0x` followed by the expected number of hex digits.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidHex;

impl fmt::Display for InvalidHex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not 0x-prefixed hex of the expected length")
    }
}

impl std::error::Error for InvalidHex {}

impl<const N: usize> FromStr for HexBytes<N> {
    type Err = InvalidHex;

    fn from_str(text: &str) -> Result<Self, InvalidHex> {
        let digits = text.strip_prefix("0x").ok_or(InvalidHex)?;
        let mut bytes = [0; N];
        hex::decode_to_slice(digits, &mut bytes).map_err(|_| InvalidHex)?;
        Ok(Self(bytes))
    }
}

impl<const N: usize> fmt::Display for HexBytes<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{}", hex::encode(self.0))
    }
}

impl<const N: usize> fmt::Debug for HexBytes<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl<const N: usize> Serialize for HexBytes<N> {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksummed_address_becomes_lowercase() {
        let address: Address = "0xABCDEFabcdefABCDEFabcdefABCDEFabcdef0123"
            .parse()
            .unwrap();
        assert_eq!(
            address.to_string(),
            "0xabcdefabcdefabcdefabcdefabcdefabcdef0123"
        );
    }

    #[test]
    fn rejects_wrong_length_and_missing_prefix() {
        for bad in ["", "0x", "0x12", "abcdefabcdefabcdefabcdefabcdefabcdef0123"] {
            assert_eq!(bad.parse::<Address>(), Err(InvalidHex), "{bad}");
        }
    }
}
