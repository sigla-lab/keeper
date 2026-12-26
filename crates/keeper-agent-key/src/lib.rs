//! Creates, stores and uses the keys that Keeper keeps: the agent key, which trades
//! on Hyperliquid, and the [identity key](IdentityKey), by which phones know it.
//!
//! [`AgentKeyStore::create`] makes a key and stores it. At every start,
//! [`AgentKeyStore::open`] checks that the stored key still belongs to the
//! recorded address and hands out an [`AgentSigner`]. That signs trading
//! requests and nothing else: no function in this crate returns the bytes of a
//! key or signs bytes chosen by the caller. The identity key works the same way,
//! and signs only the statements that `protocol/README.md` lists.
//!
//! On macOS a key is in the login keychain, in an item that only programs with
//! the code signature of its creator can read. Other programs of the same user
//! can still delete or overwrite the item, which is why `open` checks it. Other
//! platforms have no storage yet, and [`AgentKeyStore::new`] says so.
//!
//! The buffers this crate keeps a key in are wiped after use. The ones macOS
//! uses while it reads or writes the keychain are out of its reach.
#![forbid(unsafe_code)]

mod error;
mod identity;
mod leaks;
#[cfg(target_os = "macos")]
#[path = "macos.rs"]
mod platform;
#[cfg(not(target_os = "macos"))]
#[path = "unsupported.rs"]
mod platform;

pub use error::KeyError;
pub use identity::{IdentityKey, PublicKey};

use keeper_hyperliquid::{Address, L1Request, Network, SignedRequest, Signer};
use zeroize::Zeroizing;

/// The service name of the keychain items. Items under another name are not
/// found, so changing it cuts every installation off from its key.
const SERVICE: &str = "pro.sigla.keeperd";

/// Where the keys are kept. An agent key is stored under its own address.
#[derive(Debug)]
pub struct AgentKeyStore {
    items: platform::Items,
}

impl AgentKeyStore {
    /// From here on, no keychain call in this process asks the user for
    /// permission. Whatever would have asked fails instead: a daemon has nobody
    /// in front of it, and a user who is never asked by Keeper can safely refuse
    /// every such request.
    pub fn new() -> Result<Self, KeyError> {
        Self::with_service(SERVICE)
    }

    /// A store that shares nothing with the real one. For tests.
    pub fn with_service(service: &str) -> Result<Self, KeyError> {
        let items = platform::Items::open(service)?;
        Ok(Self { items })
    }

    /// Makes a new key, stores it and returns its address, which the caller has
    /// to record. Keys that already exist stay as they are.
    pub fn create(&self) -> Result<Address, KeyError> {
        let (key, address) = generate()?;
        self.items.add(&address.to_string(), &key)?;
        self.read(address)?;
        Ok(address)
    }

    /// Opens the key with the recorded `address`. Call this at start and do not
    /// start on any error. In particular, never answer an error with
    /// [`create`](Self::create): the user has not approved the new key.
    pub fn open(&self, address: Address, network: Network) -> Result<AgentSigner, KeyError> {
        let signer = self.read(address)?;
        Ok(AgentSigner { signer, network })
    }

    /// Prepares to look for a stored key in what the program has written. The key
    /// itself stays in here.
    pub fn search(&self, address: Address) -> Result<KeySearch, KeyError> {
        let stored = self.items.read(&address.to_string())?;
        check(&stored, address)?;
        KeySearch::new(&stored)
    }

    /// Makes a new identity and stores it. The caller has to record its public
    /// key.
    pub fn create_identity(&self) -> Result<IdentityKey, KeyError> {
        let (key, identity) = identity::generate()?;
        let public_key = identity.public_key();
        self.items.add(&identity::account(public_key), &key)?;
        self.open_identity(public_key)
    }

    /// Opens the identity with the recorded public key. As with
    /// [`open`](Self::open), never answer an error with a new one: every phone
    /// that is paired would take this for another Keeper.
    pub fn open_identity(&self, public_key: PublicKey) -> Result<IdentityKey, KeyError> {
        let stored = self.items.read(&identity::account(public_key))?;
        identity::check(&stored, public_key)
    }

    /// Like [`search`](Self::search), for the identity key.
    pub fn search_identity(&self, public_key: PublicKey) -> Result<KeySearch, KeyError> {
        let stored = self.items.read(&identity::account(public_key))?;
        identity::check(&stored, public_key)?;
        KeySearch::new(&stored)
    }

    /// Deletes every key in the store, recorded or not, and checks that none is
    /// left. It succeeds if there was none. An [`AgentSigner`] that is already
    /// open keeps working until it is dropped.
    pub fn destroy_all(&self) -> Result<(), KeyError> {
        self.items.delete_all()
    }

    fn read(&self, address: Address) -> Result<Signer, KeyError> {
        check(&self.items.read(&address.to_string())?, address)
    }
}

/// Tells whether some bytes have a certain key in them.
pub struct KeySearch {
    key: KeyBytes,
}

impl KeySearch {
    fn new(key: &[u8]) -> Result<Self, KeyError> {
        let key = key.try_into().map_err(|_| KeyError::NotAKey)?;
        Ok(Self {
            key: Zeroizing::new(key),
        })
    }

    /// The form in which the key is in `data`, such as `lowercase hex`. `None` if it
    /// is not in there in any of the usual forms.
    #[must_use]
    pub fn find(&self, data: &[u8]) -> Option<&'static str> {
        leaks::find(data, &self.key)
    }
}

/// Signs trading requests with the agent key, for one network.
#[derive(Debug)]
pub struct AgentSigner {
    signer: Signer,
    network: Network,
}

impl AgentSigner {
    pub fn address(&self) -> Address {
        self.signer.address()
    }

    pub fn network(&self) -> Network {
        self.network
    }

    pub fn sign(&self, request: &L1Request) -> SignedRequest {
        request.sign(&self.signer, self.network)
    }
}

type KeyBytes = Zeroizing<[u8; 32]>;

fn generate() -> Result<(KeyBytes, Address), KeyError> {
    let mut key = KeyBytes::default();
    getrandom::fill(&mut *key).map_err(|error| KeyError::Random(error.to_string()))?;
    // About one in 2^128 random values is not a key.
    let signer = Signer::from_bytes(&key).map_err(|_| KeyError::NotAKey)?;
    Ok((key, signer.address()))
}

fn check(stored: &[u8], expected: Address) -> Result<Signer, KeyError> {
    let key: &[u8; 32] = stored.try_into().map_err(|_| KeyError::NotAKey)?;
    let signer = Signer::from_bytes(key).map_err(|_| KeyError::NotAKey)?;
    let found = signer.address();
    if found != expected {
        return Err(KeyError::WrongAddress { expected, found });
    }
    Ok(signer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use keeper_hyperliquid::{Action, Cancel};

    fn request() -> L1Request {
        let cancels = vec![Cancel { asset: 0, oid: 1 }];
        L1Request::new(
            Action::Cancel {
                cancels,
                fast: false,
            },
            1,
        )
    }

    #[test]
    fn a_key_opens_only_under_its_own_address() {
        let (key, address) = generate().unwrap();
        let (_, other) = generate().unwrap();
        assert_eq!(check(&key[..], address).unwrap().address(), address);
        assert_eq!(
            check(&key[..], other).unwrap_err(),
            KeyError::WrongAddress {
                expected: other,
                found: address
            }
        );
    }

    #[test]
    fn rejects_what_is_not_a_key() {
        let (_, address) = generate().unwrap();
        for stored in [&[][..], &[1; 31], &[1; 33], &[0; 32], &[0xff; 32]] {
            assert_eq!(check(stored, address).unwrap_err(), KeyError::NotAKey);
        }
    }

    #[test]
    fn signs_like_the_key_it_wraps_and_for_its_network_only() {
        let (key, address) = generate().unwrap();
        let direct = Signer::from_bytes(&key).unwrap();
        for network in [Network::Mainnet, Network::Testnet] {
            let agent = AgentSigner {
                signer: check(&key[..], address).unwrap(),
                network,
            };
            assert_eq!(
                agent.sign(&request()).body(),
                request().sign(&direct, network).body()
            );
        }
    }

    /// Everything a caller can get from this crate, and so everything that can
    /// reach a log or a database.
    #[test]
    fn nothing_that_comes_out_holds_the_key() {
        let (key, address) = generate().unwrap();
        let (_, other) = generate().unwrap();
        let agent = AgentSigner {
            signer: check(&key[..], address).unwrap(),
            network: Network::Testnet,
        };
        let signed = agent.sign(&request());
        let mut out = format!("{agent:?} {signed:?} {}", signed.body());
        for error in [
            check(&key[..], other).unwrap_err(),
            check(&key[..31], address).unwrap_err(),
        ] {
            out += &format!("{error} {error:?}");
        }
        assert!(out.contains(&address.to_string()));
        assert_eq!(leaks::find(out.as_bytes(), &key), None);
    }

    #[test]
    #[cfg(not(target_os = "macos"))]
    fn other_platforms_have_no_storage() {
        assert_eq!(AgentKeyStore::new().unwrap_err(), KeyError::Unsupported);
    }
}
