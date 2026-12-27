//! Single values that belong to the whole installation.

use keeper_events::Timestamp;
use keeper_hyperliquid::{Address, HexBytes, Network};
use rusqlite::{OptionalExtension, Transaction, params};
use serde::{Deserialize, Deserializer, Serialize, Serializer, de::DeserializeOwned, de::Error};

use super::{Result, Store, from_json, to_json};

pub(super) const INSTALLATION: &str = "installation";
const HEARD_UNTIL: &str = "heard-until";
pub(super) const LINK_GENERATION: &str = "link-generation";
pub(super) const PAIRED_AT: &str = "paired-at";
pub(super) const AGENT_VALID_UNTIL: &str = "agent-valid-until";
pub(super) const FORMER_ACCOUNT: &str = "former-account";
pub(super) const RESET: &str = "reset";

/// Whom this Keeper trades for. Everything else in the store belongs to that
/// account. This is written once, and after a [reset](Store::finish_reset) once more
/// for the same account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Installation {
    #[serde(serialize_with = "network_name", deserialize_with = "network")]
    pub network: Network,
    /// The account, not its agent.
    #[serde(deserialize_with = "hex_bytes")]
    pub account: Address,
    /// The address of the agent key. The key itself is never in here.
    #[serde(deserialize_with = "hex_bytes")]
    pub agent: Address,
    /// The public half of the identity key, by which phones know this Keeper.
    #[serde(deserialize_with = "hex_bytes")]
    pub identity: HexBytes<32>,
}

#[expect(
    clippy::trivially_copy_pass_by_ref,
    reason = "serde passes a reference"
)]
pub(super) fn network_name<S: Serializer>(
    network: &Network,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(match network {
        Network::Mainnet => "mainnet",
        Network::Testnet => "testnet",
    })
}

pub(super) fn network<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Network, D::Error> {
    match String::deserialize(deserializer)?.as_str() {
        "mainnet" => Ok(Network::Mainnet),
        "testnet" => Ok(Network::Testnet),
        other => Err(D::Error::custom(format!("there is no network {other:?}"))),
    }
}

pub(super) fn hex_bytes<'de, D: Deserializer<'de>, const N: usize>(
    deserializer: D,
) -> Result<HexBytes<N>, D::Error> {
    String::deserialize(deserializer)?
        .parse()
        .map_err(D::Error::custom)
}

impl Store {
    /// `None` until it was set.
    pub fn installation(&self) -> Result<Option<Installation>> {
        self.setting(INSTALLATION)
    }

    /// Returns `false`, and changes nothing, if there is one already.
    pub fn set_installation(&mut self, installation: &Installation) -> Result<bool> {
        let json = to_json(installation)?;
        self.commit(0, true, |transaction| {
            let added = transaction.execute(
                "INSERT INTO settings VALUES (?1, ?2) ON CONFLICT DO NOTHING",
                params![INSTALLATION, json],
            )?;
            Ok(added == 1)
        })
    }

    /// The log has every fill and every order update of the account up to this
    /// time. `None` if that was never so.
    pub fn heard_until(&self) -> Result<Option<Timestamp>> {
        self.setting(HEARD_UNTIL)
    }

    /// See [`Store::heard_until`]. Losing the latest value does no harm: more is
    /// read again than needed.
    pub(crate) fn set_heard_until(&mut self, now: Timestamp, time: Timestamp) -> Result<()> {
        let json = to_json(&time)?;
        self.commit(now, false, |transaction| {
            put(transaction, HEARD_UNTIL, &json)
        })
    }

    /// The generation of the link between this Keeper and the user's account at the
    /// relay, or 0 when there is none.
    pub fn link_generation(&self) -> Result<u64> {
        Ok(self.setting(LINK_GENERATION)?.unwrap_or(0))
    }

    pub fn set_link_generation(&mut self, now: Timestamp, generation: u64) -> Result<()> {
        self.commit(now, true, |transaction| {
            put_link_generation(transaction, generation)
        })
    }

    /// When the first phone was paired. Removing that phone does not change this:
    /// from here on, the command line of this machine may no longer loosen anything,
    /// and there is no second first phone.
    pub fn paired_at(&self) -> Result<Option<Timestamp>> {
        self.setting(PAIRED_AT)
    }

    /// Until when the account has approved the agent, by what Hyperliquid said last.
    /// It forgets an approval some time after it has expired.
    pub fn agent_valid_until(&self) -> Result<Option<Timestamp>> {
        self.setting(AGENT_VALID_UNTIL)
    }

    pub(crate) fn set_agent_valid_until(&mut self, now: Timestamp, time: Timestamp) -> Result<()> {
        let json = to_json(&time)?;
        self.commit(now, false, |transaction| {
            put(transaction, AGENT_VALID_UNTIL, &json)
        })
    }

    pub(super) fn setting<T: DeserializeOwned>(&self, name: &str) -> Result<Option<T>> {
        self.connection
            .prepare_cached("SELECT value FROM settings WHERE name = ?1")?
            .query_row([name], |row| row.get::<_, String>(0))
            .optional()?
            .map(|json| from_json(&json))
            .transpose()
    }
}

pub(super) fn put_link_generation(transaction: &Transaction, generation: u64) -> Result<()> {
    put(transaction, LINK_GENERATION, &to_json(&generation)?)
}

pub(super) fn put(transaction: &Transaction, name: &str, json: &str) -> Result<()> {
    transaction.execute(
        "INSERT OR REPLACE INTO settings VALUES (?1, ?2)",
        params![name, json],
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_installation_is_written_once() {
        let mut store = Store::in_memory().unwrap();
        assert_eq!(store.installation().unwrap(), None);
        let first = Installation {
            network: Network::Testnet,
            account: HexBytes([1; 20]),
            agent: HexBytes([2; 20]),
            identity: HexBytes([4; 32]),
        };
        assert!(store.set_installation(&first).unwrap());
        let other = Installation {
            agent: HexBytes([3; 20]),
            ..first
        };
        assert!(!store.set_installation(&other).unwrap());
        assert_eq!(store.installation().unwrap(), Some(first));
    }

    #[test]
    fn there_is_no_link_at_first() {
        let mut store = Store::in_memory().unwrap();
        assert_eq!(store.link_generation().unwrap(), 0);
        store.set_link_generation(1, 7).unwrap();
        assert_eq!(store.link_generation().unwrap(), 7);
    }
}
