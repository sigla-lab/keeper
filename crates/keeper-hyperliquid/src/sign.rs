use crate::{Address, HexBytes};
use k256::ecdsa::SigningKey;
use serde::Serialize;
use sha3::{Digest, Keccak256};
use std::fmt;

pub(crate) type Word = [u8; 32];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Network {
    Mainnet,
    Testnet,
}

/// The bytes are zero or not below the order of the curve.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvalidKey;

impl fmt::Display for InvalidKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a valid secp256k1 private key")
    }
}

impl std::error::Error for InvalidKey {}

/// A private key in memory. It is wiped when dropped and never printed.
pub struct Signer {
    key: SigningKey,
    address: Address,
}

impl fmt::Debug for Signer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Signer")
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

impl Signer {
    /// The caller stays responsible for wiping its own copy of `bytes`.
    pub fn from_bytes(bytes: &[u8; 32]) -> Result<Self, InvalidKey> {
        let key = SigningKey::from_slice(bytes).map_err(|_| InvalidKey)?;
        let address = address_of(key.verifying_key());
        Ok(Self { key, address })
    }

    pub fn address(&self) -> Address {
        self.address
    }

    /// The same key and digest always give the same signature (RFC 6979).
    pub(crate) fn sign(&self, digest: &Word) -> Signature {
        let (signature, recovery) = self.key.sign_prehash_recoverable(digest);
        let (r, s) = signature.split_bytes();
        Signature {
            r: HexBytes(r.into()),
            s: HexBytes(s.into()),
            v: 27 + recovery.to_byte(),
        }
    }
}

pub(crate) fn address_of(key: &k256::ecdsa::VerifyingKey) -> Address {
    let point = key.to_sec1_point(false);
    let hash = keccak(&point.as_bytes()[1..]);
    let mut address = [0; 20];
    address.copy_from_slice(&hash[12..]);
    HexBytes(address)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Signature {
    pub r: HexBytes<32>,
    pub s: HexBytes<32>,
    pub v: u8,
}

pub(crate) fn keccak(data: &[u8]) -> Word {
    Keccak256::digest(data).into()
}

pub(crate) fn msgpack<T: Serialize>(action: &T) -> Vec<u8> {
    rmp_serde::to_vec_named(action).expect("actions hold only encodable types")
}

/// `keccak(msgpack ‖ nonce ‖ vault ‖ expiry)`, integers as 8 bytes big-endian:
///
/// - vault: `00`, or `01` and the 20 address bytes;
/// - expiry: nothing at all, or `00` and the time. The marker is `00`, not `01`.
pub(crate) fn l1_hash<T: Serialize>(
    action: &T,
    nonce: u64,
    vault: Option<Address>,
    expires_after: Option<u64>,
) -> Word {
    let mut data = msgpack(action);
    data.extend(nonce.to_be_bytes());
    match vault {
        None => data.push(0),
        Some(vault) => {
            data.push(1);
            data.extend(vault.0);
        }
    }
    if let Some(time) = expires_after {
        data.push(0);
        data.extend(time.to_be_bytes());
    }
    keccak(&data)
}

/// The action hash is signed inside an `Agent` struct whose `source` names the
/// network. The chain id is 1337 on both.
pub(crate) fn l1_digest(action_hash: Word, network: Network) -> Word {
    let source = match network {
        Network::Mainnet => "a",
        Network::Testnet => "b",
    };
    eip712_digest(
        "Exchange",
        1337,
        "Agent(string source,bytes32 connectionId)",
        &[keccak(source.as_bytes()), action_hash],
    )
}

/// EIP-712 digest of a struct without nested types. `fields` are the encoded
/// values in the order of `type_string`.
pub(crate) fn eip712_digest(
    domain_name: &str,
    chain_id: u64,
    type_string: &str,
    fields: &[Word],
) -> Word {
    let domain = hash_struct(
        "EIP712Domain(string name,string version,uint256 chainId,address verifyingContract)",
        &[
            keccak(domain_name.as_bytes()),
            keccak(b"1"),
            integer_word(chain_id),
            [0; 32],
        ],
    );
    let message = hash_struct(type_string, fields);
    keccak(&[&[0x19, 0x01], &domain[..], &message[..]].concat())
}

fn hash_struct(type_string: &str, fields: &[Word]) -> Word {
    let type_hash = keccak(type_string.as_bytes());
    keccak(&[&type_hash[..], fields.as_flattened()].concat())
}

pub(crate) fn integer_word(value: u64) -> Word {
    let mut word = [0; 32];
    word[24..].copy_from_slice(&value.to_be_bytes());
    word
}

pub(crate) fn address_word(address: Address) -> Word {
    let mut word = [0; 32];
    word[12..].copy_from_slice(&address.0);
    word
}
