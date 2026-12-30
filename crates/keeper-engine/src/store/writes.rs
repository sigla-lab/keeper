//! The part of the store that belongs to the ledger.

use keeper_events::{Event, EventPayload, IntentKey, Rejection, Timer, Timestamp};
use keeper_hyperliquid::Cloid;
use rusqlite::{OptionalExtension, Row, Transaction, params};

use super::commands::{CommandId, Mandate, accept, is_barred};
use super::settings::PAIRED_AT;
use super::{
    Record, Result, Store, corrupt, from_json, from_sql, insert_deployment, to_json, to_sql,
};
use crate::cloid::Tag;
use crate::engine::{By, KillSwitch, Origin, Refusal};
use crate::envelope::Envelope;
use crate::ledger::{Ledger, Write};

/// Where a write is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WriteState {
    /// It was allowed. It has certainly not been sent.
    Pending,
    /// It is about to be sent, or was. Never sent again from here on.
    Submitted,
    /// The answer was lost. Has to be looked up.
    Unresolved,
    /// Accepted or rejected, for good.
    Settled,
}

impl WriteState {
    const ALL: [Self; 4] = [
        Self::Pending,
        Self::Submitted,
        Self::Unresolved,
        Self::Settled,
    ];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Submitted => "submitted",
            Self::Unresolved => "unresolved",
            Self::Settled => "settled",
        }
    }
}

/// One write in the ledger. Its id is also the client order id, if it places an
/// order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WriteRecord {
    pub cloid: Cloid,
    /// `None` if the engine wanted it and not the strategy.
    pub key: Option<IntentKey>,
    /// `None` if the gate refused it.
    pub write: Option<Write>,
    pub state: WriteState,
    pub submitted_at: Option<Timestamp>,
    /// Set together with `submitted_at`, and used by no other write.
    pub nonce: Option<u64>,
    /// Set if it is settled and was not accepted.
    pub rejection: Option<Rejection>,
}

/// What belongs to a new version of a ledger.
#[derive(Default)]
pub(crate) struct Progress {
    /// New writes.
    pub added: Vec<WriteRecord>,
    /// Child key, its client order id and the write that places it.
    pub attached: Vec<(IntentKey, Cloid, Cloid)>,
    /// A write that is in another state now.
    pub moved: Option<WriteRecord>,
    /// The strategy was told what became of this one.
    pub reported: Option<IntentKey>,
    /// The command that asked for it.
    pub command: Option<CommandId>,
    /// Something outside is about to depend on it.
    pub sync: bool,
}

const COLUMNS: &str = "cloid, key, write, state, submitted_at, nonce, rejection";

type Columns = (
    String,
    Option<String>,
    Option<String>,
    String,
    Option<i64>,
    Option<i64>,
    Option<String>,
);

fn columns(row: &Row) -> rusqlite::Result<Columns> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
    ))
}

fn write_record(
    (cloid, key, write, state, submitted_at, nonce, rejection): Columns,
) -> Result<WriteRecord> {
    Ok(WriteRecord {
        cloid: cloid.parse().map_err(|error| corrupt(&error))?,
        key: key
            .map(|key| key.parse().map_err(|error| corrupt(&error)))
            .transpose()?,
        write: write.map(|json| from_json(&json)).transpose()?,
        state: WriteState::ALL
            .into_iter()
            .find(|known| known.as_str() == state)
            .ok_or_else(|| corrupt(&format_args!("{state:?} is no state of a write")))?,
        submitted_at: submitted_at.map(from_sql).transpose()?,
        nonce: nonce.map(from_sql).transpose()?,
        rejection: rejection.map(|json| from_json(&json)).transpose()?,
    })
}

impl Store {
    /// Makes a deployment with its first event, which is a start.
    ///
    /// Whether it may be started at all is decided in the same transaction: a phone
    /// may be paired at this very moment, by another [`Store`].
    pub(crate) fn start(
        &mut self,
        by: By,
        id: &str,
        record: &Record,
        (envelope, ledger): (&Envelope, &Ledger),
        start: &Event,
    ) -> Result<Result<Tag, Refusal>> {
        let payload = to_json(&start.payload)?;
        let (envelope, ledger) = (to_json(envelope)?, to_json(ledger)?);
        self.commit(start.time, true, |transaction| {
            if by.origin == Origin::CommandLine
                && transaction
                    .prepare("SELECT 1 FROM settings WHERE name = ?1")?
                    .exists([PAIRED_AT])?
            {
                return Ok(Err(Refusal::CommandLineNotTrusted));
            }
            // All of these come before anything is written: a refusal is no error, so
            // the transaction is committed.
            if let Some(command) = &by.command
                && !command.is_by_a_phone(transaction)?
            {
                return Ok(Err(Refusal::PhoneNotPinned));
            }
            if is_barred(transaction, id)? {
                return Ok(Err(Refusal::Superseded));
            }
            if !insert_deployment(transaction, id, record)? {
                return Ok(Err(Refusal::DeploymentExists));
            }
            transaction.execute(
                "INSERT INTO events VALUES (?1, ?2, ?3, ?4, NULL)",
                params![id, to_sql(start.seq)?, to_sql(start.time)?, payload],
            )?;
            let mut tag = Tag::preferred(id);
            while !insert_ledger(transaction, id, tag, &envelope, &ledger)? {
                tag = tag.next();
                if tag == Tag::preferred(id) {
                    return Err(corrupt(&"every short number is taken"));
                }
            }
            if let Some(command) = &by.command {
                accept(transaction, command.id)?;
            }
            Ok(Ok(tag))
        })
    }

    /// `None` also for a deployment from before a reset: nobody approves of it.
    pub(crate) fn ledger(&self, id: &str) -> Result<Option<(Tag, Envelope, Ledger)>> {
        let row = self
            .connection
            .prepare_cached(
                "SELECT tag, envelope, ledger FROM ledgers
                 WHERE deployment = ?1 AND envelope IS NOT NULL",
            )?
            .query_row([id], |row| {
                Ok((
                    row.get(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })
            .optional()?;
        row.map(|(number, envelope, ledger)| {
            let mut ledger: Ledger = from_json(&ledger)?;
            if ledger
                .markets
                .values()
                .any(|market| market.size_decimals.is_none())
            {
                // Read only the market specifications. The positions in Start
                // predate any fills recorded in the ledger.
                let payload: String = self.connection.query_row(
                    "SELECT payload FROM events WHERE deployment = ?1 AND seq = ?2",
                    params![id, to_sql(ledger.started)?],
                    |row| row.get(0),
                )?;
                let EventPayload::Start(start) = from_json(&payload)? else {
                    return Err(corrupt(&"expected the latest start"));
                };
                for info in start.markets {
                    if let Some(market) = ledger.markets.get_mut(&info.market) {
                        market.size_decimals.get_or_insert(info.size_decimals);
                    }
                }
            }
            Ok((Tag { number }, from_json(&envelope)?, ledger))
        })
        .transpose()
    }

    /// The ledger of every deployment that something trades for. Can be read while an
    /// [`Engine`](crate::Engine) runs on the same file.
    pub fn books(&self) -> Result<Vec<Ledger>> {
        let mut books = Vec::new();
        for id in self.ledgers()? {
            books.extend(self.ledger(&id)?.map(|(_, _, ledger)| ledger));
        }
        Ok(books)
    }

    /// The ids of all deployments that have a ledger.
    pub(crate) fn ledgers(&self) -> Result<Vec<String>> {
        self.connection
            .prepare_cached("SELECT deployment FROM ledgers ORDER BY deployment")?
            .query_map([], |row| row.get(0))?
            .map(|id| Ok(id?))
            .collect()
    }

    /// The phone must still be pinned at the instant the close takes effect.
    pub(crate) fn request_end(
        &mut self,
        id: &str,
        time: Timestamp,
        ledger: &Ledger,
        command: CommandId,
        mandate: Option<Mandate>,
    ) -> Result<Result<(), Refusal>> {
        let ledger = to_json(ledger)?;
        self.commit(time, true, |transaction| {
            if let Some(phone) = mandate
                && !phone.is_by_a_phone(transaction)?
            {
                return Ok(Err(Refusal::PhoneNotPinned));
            }
            transaction.execute(
                "UPDATE ledgers SET ledger = ?2 WHERE deployment = ?1",
                params![id, ledger],
            )?;
            accept(transaction, &command)?;
            Ok(Ok(()))
        })
    }

    /// Stores a new version of a ledger. All of it, or nothing.
    pub(crate) fn advance(
        &mut self,
        id: &str,
        time: Timestamp,
        ledger: &Ledger,
        step: &Progress,
    ) -> Result<()> {
        let ending = ledger.ending.is_some();
        let ledger = to_json(ledger)?;
        self.commit(time, step.sync, |transaction| {
            transaction
                .prepare_cached("UPDATE ledgers SET ledger = ?2 WHERE deployment = ?1")?
                .execute(params![id, ledger])?;
            for write in &step.added {
                transaction
                    .prepare_cached(
                        "INSERT INTO writes
                         (cloid, deployment, key, write, state, submitted_at, rejection, reported)
                         VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6, ?7)",
                    )?
                    .execute(params![
                        write.cloid.to_string(),
                        id,
                        write.key.as_ref().map(IntentKey::as_str),
                        write.write.as_ref().map(to_json).transpose()?,
                        write.state.as_str(),
                        write.rejection.as_ref().map(to_json).transpose()?,
                        // Nobody waits for the outcome of the engine's own.
                        write.key.is_none() || ending,
                    ])?;
            }
            for (key, cloid, parent) in &step.attached {
                transaction
                    .prepare_cached("INSERT INTO attached_stops VALUES (?1, ?2, ?3, ?4)")?
                    .execute(params![
                        cloid.to_string(),
                        id,
                        key.as_str(),
                        parent.to_string()
                    ])?;
            }
            if let Some(write) = &step.moved {
                transaction
                    .prepare_cached(
                        "UPDATE writes
                         SET state = ?2, submitted_at = ?3, rejection = ?4, write = ?5, nonce = ?6
                         WHERE cloid = ?1",
                    )?
                    .execute(params![
                        write.cloid.to_string(),
                        write.state.as_str(),
                        write.submitted_at.map(to_sql).transpose()?,
                        write.rejection.as_ref().map(to_json).transpose()?,
                        write.write.as_ref().map(to_json).transpose()?,
                        write.nonce.map(to_sql).transpose()?,
                    ])?;
            }
            if let Some(command) = &step.command {
                accept(transaction, command)?;
            }
            if let Some(key) = &step.reported {
                transaction
                    .prepare_cached(
                        "UPDATE writes SET reported = 1 WHERE deployment = ?1 AND key = ?2",
                    )?
                    .execute(params![id, key.as_str()])?;
            }
            Ok(())
        })
    }

    /// Stores a timer, unless there is another one with its id.
    pub(crate) fn restore_timer(&mut self, id: &str, timer: &Timer) -> Result<()> {
        self.connection
            .prepare_cached("INSERT INTO timers VALUES (?1, ?2, ?3) ON CONFLICT DO NOTHING")?
            .execute(params![id, timer.id.as_str(), to_sql(timer.at)?])?;
        Ok(())
    }

    pub(crate) fn write_of_key(&self, id: &str, key: &IntentKey) -> Result<Option<WriteRecord>> {
        self.connection
            .prepare_cached(&format!(
                "SELECT {COLUMNS} FROM writes WHERE deployment = ?1 AND key = ?2"
            ))?
            .query_row(params![id, key.as_str()], columns)
            .optional()?
            .map(write_record)
            .transpose()
    }

    /// An attached stop's parent write and the child's own id.
    pub(crate) fn attached_to(&self, id: &str, key: &IntentKey) -> Result<Option<(Cloid, Cloid)>> {
        let row = self
            .connection
            .prepare_cached(
                "SELECT parent, cloid FROM attached_stops WHERE deployment = ?1 AND key = ?2",
            )?
            .query_row(params![id, key.as_str()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .optional()?;
        row.map(|(parent, child)| {
            Ok((
                parent.parse().map_err(|error| corrupt(&error))?,
                child.parse().map_err(|error| corrupt(&error))?,
            ))
        })
        .transpose()
    }

    pub(crate) fn attached_owner(&self, cloid: Cloid) -> Result<Option<(String, IntentKey)>> {
        let row = self
            .connection
            .prepare_cached("SELECT deployment, key FROM attached_stops WHERE cloid = ?1")?
            .query_row([cloid.to_string()], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })
            .optional()?;
        row.map(|(id, key)| Ok((id, key.parse().map_err(|error| corrupt(&error))?)))
            .transpose()
    }

    /// A write with its deployment.
    pub(crate) fn write(&self, cloid: Cloid) -> Result<Option<(String, WriteRecord)>> {
        self.connection
            .prepare_cached(&format!(
                "SELECT {COLUMNS}, deployment FROM writes WHERE cloid = ?1"
            ))?
            .query_row([cloid.to_string()], |row| Ok((row.get(7)?, columns(row)?)))
            .optional()?
            .map(|(id, row)| Ok((id, write_record(row)?)))
            .transpose()
    }

    /// Every write that is not settled, with its deployment, in the order they
    /// were wanted.
    pub(crate) fn open_writes(&self) -> Result<Vec<(String, WriteRecord)>> {
        self.connection
            .prepare_cached(&format!(
                "SELECT {COLUMNS}, deployment FROM writes WHERE state <> 'settled' ORDER BY number"
            ))?
            .query_map([], |row| Ok((row.get(7)?, columns(row)?)))?
            .map(|row| {
                let (id, row) = row?;
                Ok((id, write_record(row)?))
            })
            .collect()
    }

    /// The highest nonce any write was sent with.
    pub(crate) fn last_nonce(&self) -> Result<Option<u64>> {
        self.connection
            .prepare_cached("SELECT max(nonce) FROM writes")?
            .query_row([], |row| row.get::<_, Option<i64>>(0))?
            .map(from_sql)
            .transpose()
    }

    /// Settled writes whose outcome is not in the event log yet, as far as the
    /// ledger knows.
    pub(crate) fn unreported(&self, id: &str) -> Result<Vec<WriteRecord>> {
        self.connection
            .prepare_cached(&format!(
                "SELECT {COLUMNS} FROM writes
                 WHERE deployment = ?1 AND reported = 0 AND state = 'settled' ORDER BY number"
            ))?
            .query_map([id], columns)?
            .map(|row| write_record(row?))
            .collect()
    }

    pub(crate) fn kill_switch(&self) -> Result<Option<KillSwitch>> {
        self.connection
            .query_row("SELECT state FROM kill_switch", [], |row| {
                row.get::<_, String>(0)
            })
            .optional()?
            .map(|json| from_json(&json))
            .transpose()
    }

    /// `command` is what asked for it.
    pub(crate) fn set_kill_switch(
        &mut self,
        state: &KillSwitch,
        command: Option<&CommandId>,
    ) -> Result<()> {
        let json = to_json(state)?;
        self.commit(state.changed_at, true, |transaction| {
            transaction.execute(
                "INSERT OR REPLACE INTO kill_switch VALUES (1, ?1)",
                params![json],
            )?;
            command.map_or(Ok(()), |command| accept(transaction, command))
        })
    }

    /// Like [`Store::set_kill_switch`], for a state in which it is not engaged.
    pub(crate) fn release_kill_switch(
        &mut self,
        state: &KillSwitch,
        command: Option<Mandate>,
    ) -> Result<Result<(), Refusal>> {
        let json = to_json(state)?;
        self.commit(state.changed_at, true, |transaction| {
            if let Some(command) = &command {
                if !command.is_by_a_phone(transaction)? {
                    return Ok(Err(Refusal::PhoneNotPinned));
                }
                accept(transaction, command.id)?;
            }
            transaction.execute(
                "INSERT OR REPLACE INTO kill_switch VALUES (1, ?1)",
                params![json],
            )?;
            Ok(Ok(()))
        })
    }
}

/// Returns `false` if the tag is taken.
fn insert_ledger(
    transaction: &Transaction,
    id: &str,
    tag: Tag,
    envelope: &str,
    ledger: &str,
) -> Result<bool> {
    let inserted = transaction.execute(
        "INSERT INTO ledgers VALUES (?1, ?2, ?3, ?4) ON CONFLICT (tag) DO NOTHING",
        params![id, tag.number, envelope, ledger],
    )?;
    Ok(inserted == 1)
}
