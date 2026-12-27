//! What became of the commands that people gave.

use keeper_events::Timestamp;
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::{DeviceKey, Result, Store, from_json, to_json};
use crate::engine::Refusal;

/// Chosen at random by whoever gives the command.
pub type CommandId = [u8; 16];

/// A command that a phone has signed, and that phone.
#[derive(Clone, Copy)]
pub(crate) struct Mandate<'a> {
    pub id: &'a CommandId,
    pub device: &'a DeviceKey,
}

impl Mandate<'_> {
    /// Whether the device can still sign commands. It may be removed at this very
    /// moment, by another [`Store`].
    pub(super) fn is_by_a_phone(&self, transaction: &Transaction) -> Result<bool> {
        let mut found = transaction.prepare_cached(
            "SELECT 1 FROM devices WHERE channel_key = ?1 AND command_key IS NOT NULL",
        )?;
        Ok(found.exists(params![self.device])?)
    }
}

impl Store {
    /// How a command ended. `None` if there was none with this id.
    pub(crate) fn command(&self, id: &CommandId) -> Result<Option<Result<(), Refusal>>> {
        self.connection
            .prepare_cached("SELECT refusal FROM commands WHERE id = ?1")?
            .query_row(params![id], |row| row.get::<_, Option<String>>(0))
            .optional()?
            .map(|refusal| {
                Ok(match refusal {
                    None => Ok(()),
                    Some(json) => Err(from_json(&json)?),
                })
            })
            .transpose()
    }

    /// Notes a command that changes nothing.
    pub(crate) fn refuse_command(
        &mut self,
        now: Timestamp,
        id: &CommandId,
        refusal: Refusal,
    ) -> Result<()> {
        let json = to_json(&refusal)?;
        self.commit(now, true, |transaction| {
            transaction.execute("INSERT INTO commands VALUES (?1, ?2)", params![id, json])?;
            Ok(())
        })
    }

    pub(crate) fn is_barred(&self, deployment: &str) -> Result<bool> {
        is_barred(&self.connection, deployment)
    }

    /// Keeps a deployment from ever being started, on this command.
    pub(crate) fn bar_deployment(
        &mut self,
        now: Timestamp,
        deployment: &str,
        command: &CommandId,
    ) -> Result<()> {
        self.commit(now, true, |transaction| {
            transaction.execute(
                "INSERT INTO barred_deployments VALUES (?1) ON CONFLICT DO NOTHING",
                [deployment],
            )?;
            accept(transaction, command)
        })
    }
}

pub(super) fn is_barred(connection: &Connection, deployment: &str) -> Result<bool> {
    let mut found = connection.prepare_cached("SELECT 1 FROM barred_deployments WHERE id = ?1")?;
    Ok(found.exists([deployment])?)
}

/// Notes a command together with what it does.
pub(super) fn accept(transaction: &Transaction, id: &CommandId) -> Result<()> {
    transaction.execute("INSERT INTO commands VALUES (?1, NULL)", params![id])?;
    Ok(())
}
