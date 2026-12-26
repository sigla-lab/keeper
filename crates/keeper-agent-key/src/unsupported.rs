use crate::{KeyBytes, KeyError};
use keeper_hyperliquid::Address;

/// There is no storage here, so there is no value of this type. Keys are never
/// written anywhere unprotected instead.
#[derive(Debug)]
pub(crate) enum Items {}

impl Items {
    pub fn open(_service: &str) -> Result<Self, KeyError> {
        Err(KeyError::Unsupported)
    }

    pub fn add(&self, _address: Address, _key: &KeyBytes) -> Result<(), KeyError> {
        match *self {}
    }

    pub fn read(&self, _address: Address) -> Result<Vec<u8>, KeyError> {
        match *self {}
    }

    pub fn delete_all(&self) -> Result<(), KeyError> {
        match *self {}
    }
}
