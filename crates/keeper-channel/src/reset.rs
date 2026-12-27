//! Makes a Keeper forget who it is: "Reset" in `protocol/pairing.md`.
//!
//! The order matters. Orders can only be cancelled while the agent key exists, the
//! relay can only be told while the identity key exists, and this Keeper may only count as unpaired once no key is left. Every step can be
//! done again, so whoever was interrupted runs the whole thing once more.

use std::fmt;
use std::sync::Arc;

use keeper_agent_key::{AgentKeyStore, IdentityKey, KeyError, PublicKey};
use keeper_engine::{ResetStage, Store, StoreError, clock};

use crate::relay::revoke_link;

/// Where the keys are.
pub trait Keys {
    fn open_identity(&self, public_key: PublicKey) -> Result<Arc<IdentityKey>, KeyError>;
    /// Must not succeed while there is one left.
    fn destroy_all(&self) -> Result<(), KeyError>;
}

impl Keys for AgentKeyStore {
    fn open_identity(&self, public_key: PublicKey) -> Result<Arc<IdentityKey>, KeyError> {
        Self::open_identity(self, public_key).map(Arc::new)
    }

    fn destroy_all(&self) -> Result<(), KeyError> {
        Self::destroy_all(self)
    }
}

#[derive(Debug)]
pub enum ResetError {
    Store(StoreError),
    /// The keys may still be there.
    Keys(KeyError),
}

impl fmt::Display for ResetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => error.fmt(f)?,
            Self::Keys(error) => error.fmt(f)?,
        }
        f.write_str("; the reset is not finished, run it again")
    }
}

impl std::error::Error for ResetError {}

impl From<StoreError> for ResetError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

/// Resets the Keeper that `store` belongs to, or finishes a reset. Nothing else may
/// be using the store.
///
/// `withdraw` is the last chance to use the keys, and has to end by itself. It runs
/// every time, after the reset is written down. If an earlier try has got far enough,
/// the keys are gone already, and it has to cope with that.
///
/// Ends the link at the relay if that can be reached, destroys all keys, and forgets
/// all devices and everything that was approved. The ledger stays.
pub async fn reset(
    relay_url: &str,
    keys: &impl Keys,
    store: &mut Store,
    withdraw: impl Future<Output = ()>,
    report: &(dyn Fn(&str) + Sync),
) -> Result<(), ResetError> {
    // From here on, nothing but this uses the keys again.
    store.begin_reset(clock::now())?;
    withdraw.await;
    if store.reset_stage()? == Some(ResetStage::Begun) {
        end_link(relay_url, keys, store, report).await?;
        store.set_unlinked(clock::now())?;
    }
    keys.destroy_all().map_err(ResetError::Keys)?;
    report("all keys are destroyed");
    store.finish_reset(clock::now())?;
    Ok(())
}

/// Never fails because of the relay. Whoever controls it could prevent a reset
/// otherwise, and without the identity key nobody can use the link anyway.
async fn end_link(
    relay_url: &str,
    keys: &impl Keys,
    store: &Store,
    report: &(dyn Fn(&str) + Sync),
) -> Result<(), StoreError> {
    let generation = store.link_generation()?;
    let Some(installation) = store.installation()?.filter(|_| generation != 0) else {
        report("there is no link at the relay to end");
        return Ok(());
    };
    let ended = match keys.open_identity(installation.identity) {
        Ok(identity) => revoke_link(relay_url, identity, generation).await,
        Err(error) => Err(error.to_string()),
    };
    match ended {
        Ok(()) => report("the relay has ended the link to the account"),
        Err(error) => report(&format!(
            "the relay was not told that the link has ended: {error}. Nobody can use the \
             link once the identity key is destroyed"
        )),
    }
    Ok(())
}
