//! Client order ids: the names under which Hyperliquid knows Keeper's orders.
//!
//! | Bytes | Contents |
//! |---|---|
//! | 0–1 | [`KEEPER`], the same for every Keeper |
//! | 2–3 | the deployment's short number, see [`Tag`] |
//! | 4–15 | start of a hash of the deployment, the key and the leg |
//!
//! The first four bytes are there to be recognized: a Keeper that has lost its
//! ledger can still tell which open orders of the account came from a Keeper and
//! which of them belong together. Whether an order is one of its own is for the
//! ledger to say, not for these bytes: anybody can choose any client order id.

use keeper_hyperliquid::Cloid;
use sha2::{Digest, Sha256};

/// Marks an order as placed by a Keeper. It does not say by which one, because
/// the one that has to recognize it may be another than the one that placed it.
pub const KEEPER: [u8; 2] = *b"KP";

/// Never change it: orders that are open under the old ids would be lost.
const CONTEXT: &[u8] = b"sigla-keeper/v1/cloid";

/// The recognizable part of a client order id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Tag {
    /// The deployment's short number, unique within one ledger. It starts from a
    /// hash of the deployment's id and not from 1, so that two Keepers that one
    /// account had one after the other are unlikely to use the same.
    pub number: u16,
}

impl Tag {
    /// The first choice for a deployment. If it is taken, the next one is.
    pub(crate) fn preferred(deployment: &str) -> Self {
        let hash = Sha256::digest(deployment);
        Self {
            number: u16::from_be_bytes([hash[0], hash[1]]),
        }
    }

    pub(crate) const fn next(self) -> Self {
        Self {
            number: self.number.wrapping_add(1),
        }
    }

    /// Reads the tag of an order. `None` if no Keeper placed it.
    #[must_use]
    pub fn of(cloid: Cloid) -> Option<Self> {
        let [a, b, c, d, ..] = cloid.0;
        ([a, b] == KEEPER).then(|| Self {
            number: u16::from_be_bytes([c, d]),
        })
    }

    /// The id for one write of a deployment. The same input gives the same id,
    /// for good.
    ///
    /// `leg` tells apart the orders of one intent. The parent is leg 0, its stop leg 1.
    #[must_use]
    pub fn cloid(self, deployment: &str, key: &str, leg: u8) -> Cloid {
        let mut hash = Sha256::new();
        // With their lengths, or "ab" + "c" would be the same as "a" + "bc".
        for part in [CONTEXT, deployment.as_bytes(), key.as_bytes(), &[leg]] {
            hash.update((part.len() as u64).to_be_bytes());
            hash.update(part);
        }
        let mut bytes = [0; 16];
        bytes[..2].copy_from_slice(&KEEPER);
        bytes[2..4].copy_from_slice(&self.number.to_be_bytes());
        bytes[4..].copy_from_slice(&hash.finalize()[..12]);
        keeper_hyperliquid::HexBytes(bytes)
    }
}

/// `#[serde(with = "crate::cloid::text")]`
pub(crate) mod text {
    use keeper_hyperliquid::Cloid;
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(cloid: &Cloid, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(cloid)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Cloid, D::Error> {
        String::deserialize(deserializer)?
            .parse()
            .map_err(D::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Calculated by a separate program from the description above.
    #[test]
    fn the_same_input_gives_the_same_id_for_good() {
        let tag = Tag::preferred("dca");
        assert_eq!(tag.number, 958);
        for (leg, expected) in [
            (0, "0x4b5003be44a24f0b0b11697da904f580"),
            (1, "0x4b5003be7571129ed102ff1fd01ebfe1"),
        ] {
            let cloid = tag.cloid("dca", "buy-1767225600000", leg);
            assert_eq!(cloid.to_string(), expected);
        }
    }

    #[test]
    fn every_part_of_the_input_counts() {
        let tag = Tag { number: 7 };
        let ids = [
            tag.cloid("ab", "c", 0),
            tag.cloid("a", "bc", 0),
            tag.cloid("ab", "c", 1),
            tag.cloid("ab", "d", 0),
            Tag { number: 8 }.cloid("ab", "c", 0),
        ];
        for (index, id) in ids.iter().enumerate() {
            assert!(!ids[..index].contains(id), "{index}");
        }
    }

    #[test]
    fn the_first_four_bytes_name_the_deployment() {
        for number in [0, 958, u16::MAX] {
            let tag = Tag { number };
            assert_eq!(Tag::of(tag.cloid("dca", "key", 0)), Some(tag));
        }
        assert_eq!(Tag::of(keeper_hyperliquid::HexBytes([0; 16])), None);
    }
}
