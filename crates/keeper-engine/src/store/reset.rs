//! What a reset leaves of the store.
//!
//! A reset destroys keys that are not in here, so it cannot be one transaction. It
//! is written down before anything is destroyed, and from then on there is only one
//! way to go on: finishing it. As long as a key may exist, this Keeper still counts
//! as paired.

use keeper_events::Timestamp;
use keeper_hyperliquid::{Address, Network};
use serde::{Deserialize, Serialize};

use super::settings::{
    AGENT_VALID_UNTIL, FORMER_ACCOUNT, INSTALLATION, LINK_GENERATION, PAIRED_AT, RESET, put,
};
use super::{Result, Store, to_json};

/// How far a reset has come.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ResetStage {
    /// The relay may still know the link.
    Begun,
    /// The relay has ended the link, or could not be asked. The keys may be gone.
    Unlinked,
}

impl Store {
    /// `None` unless a reset was begun and is not finished. Nothing may trade, pair
    /// or make keys while it is set.
    pub fn reset_stage(&self) -> Result<Option<ResetStage>> {
        self.setting(RESET)
    }

    /// Begins a reset. One that has begun stays where it is.
    pub fn begin_reset(&mut self, now: Timestamp) -> Result<()> {
        let json = to_json(&ResetStage::Begun)?;
        self.commit(now, true, |transaction| {
            transaction.execute(
                "INSERT INTO settings VALUES (?1, ?2) ON CONFLICT DO NOTHING",
                [RESET, &json],
            )?;
            Ok(())
        })
    }

    pub fn set_unlinked(&mut self, now: Timestamp) -> Result<()> {
        let json = to_json(&ResetStage::Unlinked)?;
        self.commit(now, true, |transaction| put(transaction, RESET, &json))
    }

    /// Ends a reset, once no key is left: forgets who was paired and everything that
    /// was approved. The log, the ledger, the kill switch and the account stay.
    pub fn finish_reset(&mut self, now: Timestamp) -> Result<()> {
        let account = self.former_account()?;
        let account = account.map(|account| to_json(&account)).transpose()?;
        self.commit(now, true, |transaction| {
            if let Some(json) = &account {
                put(transaction, FORMER_ACCOUNT, json)?;
            }
            transaction.execute_batch(
                "DELETE FROM devices;
                 DELETE FROM commands;
                 UPDATE ledgers SET envelope = NULL;",
            )?;
            for name in [
                INSTALLATION,
                PAIRED_AT,
                LINK_GENERATION,
                AGENT_VALID_UNTIL,
                RESET,
            ] {
                transaction.execute("DELETE FROM settings WHERE name = ?1", [name])?;
            }
            Ok(())
        })
    }

    /// The account that the ledger belongs to, also after a reset.
    pub fn former_account(&self) -> Result<Option<FormerAccount>> {
        Ok(match self.installation()? {
            Some(installation) => Some(FormerAccount {
                network: installation.network,
                account: installation.account,
            }),
            None => self.setting(FORMER_ACCOUNT)?,
        })
    }
}

/// See [`Store::former_account`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FormerAccount {
    #[serde(
        serialize_with = "super::settings::network_name",
        deserialize_with = "super::settings::network"
    )]
    pub network: Network,
    #[serde(deserialize_with = "super::settings::hex_bytes")]
    pub account: Address,
}

#[cfg(test)]
mod tests {
    use keeper_hyperliquid::HexBytes;

    use super::*;
    use crate::{Installation, Phone};

    #[test]
    fn a_reset_goes_on_where_it_was_and_keeps_the_account() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("keeper.db");
        let mut store = Store::open(&path).unwrap();
        let first = Installation {
            network: Network::Testnet,
            account: HexBytes([1; 20]),
            agent: HexBytes([2; 20]),
            identity: HexBytes([3; 32]),
        };
        store.set_installation(&first).unwrap();
        let phone = Phone {
            channel_key: [1; 65],
            command_key: [2; 65],
            claims_sha256: [3; 32],
            receipt: vec![],
        };
        store.pair(1, &phone, 7).unwrap();
        assert_eq!(store.reset_stage().unwrap(), None);
        store.begin_reset(2).unwrap();
        store.set_unlinked(3).unwrap();
        store.begin_reset(4).unwrap();

        // Nothing is forgotten before the keys are gone.
        let mut store = Store::open(&path).unwrap();
        assert_eq!(store.reset_stage().unwrap(), Some(ResetStage::Unlinked));
        assert_eq!(store.paired_at().unwrap(), Some(1));
        assert_eq!(store.installation().unwrap(), Some(first));

        for _ in 0..2 {
            store.finish_reset(5).unwrap();
            assert_eq!(store.reset_stage().unwrap(), None);
            assert_eq!(store.paired_at().unwrap(), None);
            assert_eq!(store.devices().unwrap(), Vec::<[u8; 65]>::new());
            assert_eq!(store.link_generation().unwrap(), 0);
            assert_eq!(store.installation().unwrap(), None);
            let account = store.former_account().unwrap().unwrap();
            assert_eq!(account.account, first.account);
        }
    }
}
