use crate::{KeyBytes, KeyError};
use security_framework::{
    base::Error,
    item::{ItemClass, ItemSearchOptions, Limit, Reference, SearchResult},
    os::macos::keychain::SecKeychain,
};
use std::fmt;
use zeroize::Zeroizing;

const ITEM_NOT_FOUND: i32 = -25300;

/// The generic passwords of one service in one keychain. The account name of an
/// item says which key it is.
pub(crate) struct Items {
    keychain: SecKeychain,
    service: String,
}

impl fmt::Debug for Items {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Items")
            .field("service", &self.service)
            .finish_non_exhaustive()
    }
}

impl Items {
    /// Uses the default keychain, which is the login keychain unless the user
    /// has chosen another one.
    pub fn open(service: &str) -> Result<Self, KeyError> {
        let keychain = SecKeychain::default().map_err(failed("opening the keychain of"))?;
        Self::in_keychain(keychain, service)
    }

    fn in_keychain(keychain: SecKeychain, service: &str) -> Result<Self, KeyError> {
        let no_prompts = SecKeychain::disable_user_interaction()
            .map_err(failed("turning off permission requests for"))?;
        // Dropping it would turn them on again.
        std::mem::forget(no_prompts);
        Ok(Self {
            keychain,
            service: service.to_owned(),
        })
    }

    /// Fails if there is an item already. Updating it would keep its access
    /// list, and with it the access of whichever program had created it.
    pub fn add(&self, account: &str, key: &KeyBytes) -> Result<(), KeyError> {
        self.keychain
            .add_generic_password(&self.service, account, &key[..])
            .map_err(failed("storing"))
    }

    pub fn read(&self, account: &str) -> Result<Zeroizing<Vec<u8>>, KeyError> {
        match self.keychain.find_generic_password(&self.service, account) {
            Ok((data, _item)) => Ok(Zeroizing::new(data.to_vec())),
            Err(error) if error.code() == ITEM_NOT_FOUND => Err(KeyError::NotFound(account.into())),
            Err(error) => Err(failed("reading")(error)),
        }
    }

    pub fn delete_all(&self) -> Result<(), KeyError> {
        // Not `ItemSearchOptions::delete`: that one fails with -25244
        // (`errSecInvalidOwnerEdit`) unless the very build that created the item
        // calls it, so no version could delete the key of an earlier one.
        for found in self.search()? {
            if let SearchResult::Ref(Reference::KeychainItem(item)) = found {
                item.delete();
            }
        }
        // `delete` reports no error, so look again.
        if self.search()?.is_empty() {
            Ok(())
        } else {
            Err(KeyError::NotDeleted)
        }
    }

    /// Reads no secret, so it also finds items that this program may not open.
    fn search(&self) -> Result<Vec<SearchResult>, KeyError> {
        let found = ItemSearchOptions::new()
            .keychains(std::slice::from_ref(&self.keychain))
            .class(ItemClass::generic_password())
            .service(&self.service)
            .limit(Limit::All)
            .load_refs(true)
            .search();
        match found {
            Err(error) if error.code() == ITEM_NOT_FOUND => Ok(Vec::new()),
            found => found.map_err(failed("looking for")),
        }
    }
}

fn failed(doing: &'static str) -> impl Fn(Error) -> KeyError {
    move |error| KeyError::Keychain {
        doing,
        code: error.code(),
        message: error.message().unwrap_or_default(),
    }
}

/// Against a keychain file of their own. What depends on code signatures is
/// covered by `scripts/check-agent-key`.
#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AgentKeyStore, IdentityKey, generate, identity, leaks};
    use keeper_hyperliquid::{Address, Network};
    use security_framework::os::macos::keychain::CreateOptions;
    use std::{
        path::PathBuf,
        process::Command,
        sync::atomic::{AtomicU32, Ordering},
    };

    struct TestStore {
        store: AgentKeyStore,
        path: PathBuf,
    }

    impl TestStore {
        fn new() -> Self {
            static COUNT: AtomicU32 = AtomicU32::new(0);
            let path = std::env::temp_dir().join(format!(
                "keeper-agent-key-{}-{}.keychain-db",
                std::process::id(),
                COUNT.fetch_add(1, Ordering::Relaxed)
            ));
            let keychain = CreateOptions::new().password("test").create(&path).unwrap();
            let items = Items::in_keychain(keychain, "pro.sigla.keeperd.test").unwrap();
            Self {
                store: AgentKeyStore { items },
                path,
            }
        }

        fn overwrite(&self, address: Address, data: &[u8]) {
            let keychain = &self.store.items.keychain;
            let (_, mut item) = keychain
                .find_generic_password(&self.store.items.service, &address.to_string())
                .unwrap();
            item.set_password(data).unwrap();
        }

        fn open_error(&self, address: Address) -> KeyError {
            self.store.open(address, Network::Testnet).unwrap_err()
        }
    }

    impl Drop for TestStore {
        fn drop(&mut self) {
            let deleted = Command::new("security")
                .arg("delete-keychain")
                .arg(&self.path)
                .status();
            assert!(deleted.is_ok_and(|status| status.success()));
        }
    }

    #[test]
    fn creates_and_opens_several_keys() {
        let test = TestStore::new();
        let first = test.store.create().unwrap();
        let second = test.store.create().unwrap();
        assert_ne!(first, second);
        for address in [first, second] {
            let agent = test.store.open(address, Network::Testnet).unwrap();
            assert_eq!(agent.address(), address);
        }
    }

    #[test]
    fn refuses_a_missing_key_and_creates_none() {
        let test = TestStore::new();
        let (_, address) = generate().unwrap();
        assert_eq!(
            test.open_error(address),
            KeyError::NotFound(address.to_string())
        );
        assert_eq!(
            test.open_error(address),
            KeyError::NotFound(address.to_string())
        );
    }

    #[test]
    fn refuses_a_key_that_was_replaced() {
        let test = TestStore::new();
        let expected = test.store.create().unwrap();
        let (other, found) = generate().unwrap();
        test.overwrite(expected, &other[..]);
        assert_eq!(
            test.open_error(expected),
            KeyError::WrongAddress { expected, found }
        );
        test.overwrite(expected, b"garbage");
        assert_eq!(test.open_error(expected), KeyError::NotAKey);
    }

    #[test]
    fn never_writes_into_an_existing_item() {
        let test = TestStore::new();
        let address = test.store.create().unwrap();
        let (other, _) = generate().unwrap();
        let error = test
            .store
            .items
            .add(&address.to_string(), &other)
            .unwrap_err();
        assert!(
            matches!(error, KeyError::Keychain { code: -25299, .. }),
            "{error}"
        );
        assert!(test.store.open(address, Network::Testnet).is_ok());
    }

    #[test]
    fn opens_an_identity_only_if_it_is_the_recorded_one() {
        let test = TestStore::new();
        let identity = test.store.create_identity().unwrap();
        let expected = identity.public_key();
        let opened = test.store.open_identity(expected).unwrap();
        assert_eq!(opened.public_key(), expected);

        let missing = IdentityKey::ephemeral().unwrap().public_key();
        assert!(matches!(
            test.store.open_identity(missing).unwrap_err(),
            KeyError::NotFound(_)
        ));

        let (other, _) = generate().unwrap();
        let account = identity::account(expected);
        let (_, mut item) = test
            .store
            .items
            .keychain
            .find_generic_password(&test.store.items.service, &account)
            .unwrap();
        item.set_password(&other[..]).unwrap();
        assert!(matches!(
            test.store.open_identity(expected).unwrap_err(),
            KeyError::WrongIdentity { .. }
        ));

        test.store.destroy_all().unwrap();
        assert!(matches!(
            test.store.open_identity(expected).unwrap_err(),
            KeyError::NotFound(_)
        ));
    }

    #[test]
    fn destroys_every_key() {
        let test = TestStore::new();
        test.store.destroy_all().unwrap();
        let addresses = [test.store.create().unwrap(), test.store.create().unwrap()];
        test.store.destroy_all().unwrap();
        for address in addresses {
            assert_eq!(
                test.open_error(address),
                KeyError::NotFound(address.to_string())
            );
        }
    }

    #[test]
    fn what_comes_out_of_the_keychain_does_not_hold_the_key() {
        let test = TestStore::new();
        let address = test.store.create().unwrap();
        let stored = test.store.items.read(&address.to_string()).unwrap();
        let key = stored.as_slice().try_into().unwrap();
        let agent = test.store.open(address, Network::Testnet).unwrap();
        let duplicate = test
            .store
            .items
            .add(&address.to_string(), &KeyBytes::new(key))
            .unwrap_err();
        let out = format!("{:?} {agent:?} {duplicate} {duplicate:?}", test.store);
        assert_eq!(leaks::find(out.as_bytes(), &key), None);
        // The keychain file is encrypted.
        let file = std::fs::read(&test.path).unwrap();
        assert_eq!(leaks::find(&file, &key), None);
    }
}
