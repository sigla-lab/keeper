use crate::PublicKey;
use keeper_hyperliquid::Address;
use std::fmt;

/// Why there is no usable key. No variant holds any part of a key.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum KeyError {
    /// This platform has no key storage yet.
    Unsupported,
    /// There is no key with this account name.
    NotFound(String),
    /// What is stored is not a private key.
    NotAKey,
    /// What is stored is the key of another address.
    WrongAddress { expected: Address, found: Address },
    /// What is stored is the key of another identity.
    WrongIdentity {
        expected: PublicKey,
        found: PublicKey,
    },
    /// The keychain refused. -25293 (`errSecAuthFailed`) on a read means that
    /// this program does not have the code signature that created the item, or
    /// that another program has overwritten it.
    Keychain {
        doing: &'static str,
        code: i32,
        message: String,
    },
    /// Items are still there after deleting them.
    NotDeleted,
    /// The system gave no random bytes.
    Random(String),
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unsupported => f.write_str("storing keys is not supported on this platform yet"),
            Self::NotFound(account) => write!(f, "there is no stored key for {account}"),
            Self::NotAKey => f.write_str("the stored key is not a valid private key"),
            Self::WrongAddress { expected, found } => write!(
                f,
                "the stored key belongs to {found}, not to the recorded agent {expected}"
            ),
            Self::WrongIdentity { expected, found } => write!(
                f,
                "the stored key belongs to {found}, not to the recorded identity {expected}"
            ),
            Self::Keychain {
                doing,
                code,
                message,
            } => write!(f, "{doing} a key failed: {message} ({code})"),
            Self::NotDeleted => f.write_str("a key is still in the keychain after deleting it"),
            Self::Random(message) => write!(f, "no random bytes from the system: {message}"),
        }
    }
}

impl std::error::Error for KeyError {}
