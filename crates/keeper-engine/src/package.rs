//! A strategy package on disk: a directory with `manifest.json` and
//! `component.wasm`. `keeper-strategy-build` makes one.

use std::path::Path;
use std::{fmt, io};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::manifest::{InvalidManifest, Manifest};

/// SHA-256 of some bytes, written in lower-case hex.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Hash([u8; 32]);

impl Hash {
    #[must_use]
    pub fn of(bytes: &[u8]) -> Self {
        Self(Sha256::digest(bytes).into())
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

impl From<[u8; 32]> for Hash {
    fn from(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }
}

impl fmt::Display for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex::encode(self.0))
    }
}

impl fmt::Debug for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl From<Hash> for String {
    fn from(hash: Hash) -> Self {
        hash.to_string()
    }
}

impl TryFrom<String> for Hash {
    type Error = hex::FromHexError;

    fn try_from(text: String) -> Result<Self, hex::FromHexError> {
        let mut bytes = [0; 32];
        hex::decode_to_slice(text, &mut bytes)?;
        Ok(Self(bytes))
    }
}

/// A strategy package. Nothing here proves who made it.
pub struct Package {
    pub manifest: Manifest,
    /// As it was read.
    pub manifest_text: String,
    /// Hash of the text of the manifest.
    pub manifest_hash: Hash,
    pub component: Vec<u8>,
    /// Identifies the version of the strategy: another compiler setting gives
    /// another component, even from the same source.
    pub component_hash: Hash,
}

#[derive(Debug)]
pub enum PackageError {
    Read(String, io::Error),
    Manifest(InvalidManifest),
}

impl fmt::Display for PackageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(path, error) => write!(f, "{path}: {error}"),
            Self::Manifest(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for PackageError {}

impl Package {
    pub fn new(manifest: &str, component: Vec<u8>) -> Result<Self, InvalidManifest> {
        Ok(Self {
            manifest_hash: Hash::of(manifest.as_bytes()),
            manifest: Manifest::read(manifest)?,
            manifest_text: manifest.to_owned(),
            component_hash: Hash::of(&component),
            component,
        })
    }

    pub fn read(directory: &Path) -> Result<Self, PackageError> {
        let read = |file: &str| {
            let path = directory.join(file);
            std::fs::read(&path)
                .map_err(|error| PackageError::Read(path.display().to_string(), error))
        };
        let component = read("component.wasm")?;
        let manifest = String::from_utf8(read("manifest.json")?)
            .map_err(|error| PackageError::Manifest(InvalidManifest::new(error)))?;
        Self::new(&manifest, component).map_err(PackageError::Manifest)
    }
}
