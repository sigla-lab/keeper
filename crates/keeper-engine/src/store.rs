//! The event log, the ledger and what else has to survive a crash, in one SQLite
//! file.
//!
//! For every deployment the log holds each event and, next to it, what the
//! strategy made of it. The strategy's state is kept in its latest version only,
//! and is replaced in the same transaction that writes the outcome. It is
//! whatever the strategy returned; candles are in the log and not in there.
//!
//! # When a write is on disk
//!
//! A commit always survives a crash of this program. Surviving a power cut takes
//! a sync of the disk, and on a busy machine one was seen to take 10 seconds
//! (SIG-351). So the rule is:
//!
//! - Whatever is about to be noticed outside this program is synced first: an
//!   outcome with an order, a cancellation or a notification in it, the note in
//!   the ledger that a write is being sent, and everything that starts or stops a
//!   deployment.
//! - Everything else, market data above all, waits for the next sync, at most
//!   [`MAX_UNSYNCED_MS`]. An order never has to queue behind it.
//!
//! SQLite's write-ahead log is synced as a whole and in order. A power cut
//! therefore cuts off the end of the event log and never leaves a hole, and
//! nothing that is cut off had any effect outside.

use std::fmt;
use std::path::Path;
use std::time::Duration;

use keeper_events::{Event, EventPayload, Intent, Timer, TimerId, Timestamp};
use rusqlite::{
    Connection, OptionalExtension, Transaction, TransactionBehavior, named_params, params,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::engine::Refusal;
use crate::host::{Control, Failure};
use crate::package::Hash;

mod commands;
mod devices;
mod reset;
mod settings;
mod writes;

use commands::accept;

pub use commands::CommandId;
pub(crate) use commands::Mandate;
pub use devices::{DeviceKey, Phone};
pub use reset::{FormerAccount, ResetStage};
pub use settings::Installation;
pub(crate) use writes::{Progress, WriteRecord, WriteState};

/// How much of the log a power cut may cost, in milliseconds of event time.
///
/// An interim value, chosen from the mid-run report of the wasmtime soak in
/// SIG-351. To be reviewed when that run is finished.
pub const MAX_UNSYNCED_MS: u64 = 60_000;

/// How long to wait while another [`Store`] writes to the same file. A sync of the
/// disk was seen to take 10 seconds.
const LONGEST_WAIT: Duration = Duration::from_secs(60);

/// Kept in `PRAGMA user_version`.
const SCHEMA_VERSION: i64 = 8;

/// A child has its own identity, but shares the parent's write and answer.
const ATTACHED_STOPS: &str = "
CREATE TABLE attached_stops (
  cloid      TEXT PRIMARY KEY,
  deployment TEXT NOT NULL REFERENCES ledgers (deployment),
  key        TEXT NOT NULL,
  parent     TEXT NOT NULL REFERENCES writes (cloid),
  UNIQUE (deployment, key)
) STRICT, WITHOUT ROWID;
";

const SCHEMA: &str = "
CREATE TABLE deployments (
  id             TEXT PRIMARY KEY,
  component_hash TEXT NOT NULL,
  manifest_hash  TEXT NOT NULL,
  params         TEXT NOT NULL,
  status         TEXT NOT NULL,
  -- Time of the latest start. Timers from before it were missed.
  running_since  INTEGER NOT NULL,
  -- What the latest successful evaluation returned.
  state          BLOB NOT NULL,
  view           TEXT
) STRICT;

CREATE TABLE events (
  deployment TEXT NOT NULL REFERENCES deployments (id),
  seq        INTEGER NOT NULL,
  time       INTEGER NOT NULL,
  payload    TEXT NOT NULL,
  -- The same thing reported twice has the same identity. NULL for events that
  -- cannot be reported twice.
  identity   TEXT,
  PRIMARY KEY (deployment, seq),
  UNIQUE (deployment, identity)
) STRICT, WITHOUT ROWID;

-- Written after the event. An event without an outcome was still being
-- evaluated when the program ended.
CREATE TABLE outcomes (
  deployment TEXT NOT NULL,
  seq        INTEGER NOT NULL,
  outcome    TEXT NOT NULL,
  PRIMARY KEY (deployment, seq),
  FOREIGN KEY (deployment, seq) REFERENCES events (deployment, seq)
) STRICT, WITHOUT ROWID;

CREATE TABLE timers (
  deployment TEXT NOT NULL REFERENCES deployments (id),
  id         TEXT NOT NULL,
  at         INTEGER NOT NULL,
  PRIMARY KEY (deployment, id)
) STRICT, WITHOUT ROWID;

CREATE TABLE ledgers (
  deployment TEXT PRIMARY KEY REFERENCES deployments (id),
  -- The deployment's part of the client order ids.
  tag        INTEGER NOT NULL UNIQUE,
  -- What the user approved. NULL after a reset: the deployment is history then, and
  -- nothing trades for it any more.
  envelope   TEXT,
  ledger     TEXT NOT NULL
) STRICT, WITHOUT ROWID;

-- Every write that was ever wanted, also those that were refused. They are never
-- deleted: that a key is in here is what keeps it from being used again.
CREATE TABLE writes (
  -- In the order they were wanted.
  number       INTEGER PRIMARY KEY,
  cloid        TEXT NOT NULL UNIQUE,
  deployment   TEXT NOT NULL REFERENCES ledgers (deployment),
  -- NULL if the engine wanted it and not the strategy.
  key          TEXT,
  -- What to send. NULL if the gate refused it.
  write        TEXT,
  state        TEXT NOT NULL,
  submitted_at INTEGER,
  -- What Hyperliquid tells requests apart by. Set together with submitted_at.
  nonce        INTEGER UNIQUE,
  -- Set if it is settled and was not accepted.
  rejection    TEXT,
  -- Whether the strategy was told how it ended.
  reported     INTEGER NOT NULL,
  UNIQUE (deployment, key)
) STRICT;
CREATE INDEX open_writes ON writes (number) WHERE state <> 'settled';
CREATE INDEX unreported_writes ON writes (deployment, number) WHERE reported = 0;

-- Single values, as JSON. For their names see `store/settings.rs`.
CREATE TABLE settings (
  name  TEXT PRIMARY KEY,
  value TEXT NOT NULL
) STRICT, WITHOUT ROWID;

-- The devices that Keeper lets into the encrypted channel.
CREATE TABLE devices (
  -- P-256, an uncompressed point.
  channel_key   BLOB PRIMARY KEY,
  pinned_at     INTEGER NOT NULL,
  -- The rest is about phones that were paired, and NULL for other devices.
  -- P-256, an uncompressed point. Signs commands.
  command_key   BLOB,
  -- What the phone said about itself when it was paired.
  claims_sha256 BLOB,
  -- The answer to that: a serialized SignedPairingReceipt.
  receipt       BLOB
) STRICT, WITHOUT ROWID;

-- Every command that was carried out or refused, so that a repeat gets the same
-- answer and does nothing.
CREATE TABLE commands (
  id      BLOB PRIMARY KEY,
  -- NULL if it was accepted.
  refusal TEXT
) STRICT, WITHOUT ROWID;

-- Deployments that were paused before they were started. They never will be.
CREATE TABLE barred_deployments (
  id TEXT PRIMARY KEY
) STRICT, WITHOUT ROWID;

-- One row, or none if it was never engaged.
CREATE TABLE kill_switch (
  id    INTEGER PRIMARY KEY CHECK (id = 1),
  state TEXT NOT NULL
) STRICT;
";

#[derive(Debug)]
pub enum StoreError {
    Sqlite(rusqlite::Error),
    /// Written by a newer version of this program, or not by this program.
    UnknownVersion(i64),
    Corrupt(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sqlite(error) => write!(f, "the event log does not work: {error}"),
            Self::UnknownVersion(version) => {
                write!(f, "the event log has the unknown version {version}")
            }
            Self::Corrupt(what) => write!(f, "the event log is damaged: {what}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

type Result<T, E = StoreError> = std::result::Result<T, E>;

/// What a strategy made of an event.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Outcome {
    /// The state was replaced. These are the intents, in order.
    Evaluated(Vec<Intent>),
    /// The strategy also requested a change of status.
    Controlled {
        intents: Vec<Intent>,
        control: Control,
    },
    /// A late report belongs to the ledger alone.
    Skipped,
    /// The deployment is at fault. The state stayed as it was and there are no
    /// intents.
    Failed(Failure),
}

impl Outcome {
    pub(crate) fn intents(&self) -> &[Intent] {
        match self {
            Self::Evaluated(intents) | Self::Controlled { intents, .. } => intents,
            Self::Skipped | Self::Failed(_) => &[],
        }
    }

    pub(crate) fn control(&self) -> Option<&Control> {
        match self {
            Self::Controlled { control, .. } => Some(control),
            _ => None,
        }
    }

    pub(crate) fn status(&self, managed: bool) -> Option<Status> {
        match self {
            // Bare replay has no venue to settle with.
            Self::Controlled {
                control: Control::End {
                    close_position: false,
                },
                ..
            } if !managed => Some(Status::Ended),
            Self::Controlled { .. } => Some(Status::Paused),
            _ => None,
        }
    }
}

/// Where a deployment is in its life.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Status {
    /// Created, but there was no `Start` yet.
    New,
    Running,
    Paused,
    Ended,
}

/// Everything about a deployment except its log.
#[derive(Clone, Debug)]
pub(crate) struct Record {
    pub component_hash: Hash,
    pub manifest_hash: Hash,
    pub params: String,
    pub status: Status,
    pub running_since: Timestamp,
    pub state: Vec<u8>,
    pub view: Option<String>,
}

/// One entry of the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEntry {
    pub event: Event,
    /// `None` while the event is being evaluated.
    pub outcome: Option<Outcome>,
}

/// Several of them may be open on one file, also in one program.
pub struct Store {
    connection: Connection,
    /// Event time of the latest commit that was synced.
    pub(crate) synced: Option<Timestamp>,
    /// Tests only: how many more commits go through before the program dies.
    #[cfg(test)]
    pub(crate) commits_left: Option<usize>,
    /// Tests only: nothing can be written.
    #[cfg(test)]
    pub(crate) disk_full: bool,
}

impl Store {
    pub fn open(path: &Path) -> Result<Self> {
        Self::new(Connection::open(path)?)
    }

    /// For replays: gone when dropped.
    pub fn in_memory() -> Result<Self> {
        Self::new(Connection::open_in_memory()?)
    }

    fn new(mut connection: Connection) -> Result<Self> {
        connection.busy_timeout(LONGEST_WAIT)?;
        connection.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA foreign_keys = ON;
             -- Without these two, macOS leaves the data in the cache of the disk.
             PRAGMA fullfsync = ON;
             PRAGMA checkpoint_fullfsync = ON;",
        )?;
        let version = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        match version {
            SCHEMA_VERSION => {}
            0 | 7 => {
                let transaction = connection.transaction()?;
                if version == 0 {
                    transaction.execute_batch(SCHEMA)?;
                }
                transaction.execute_batch(ATTACHED_STOPS)?;
                transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
                transaction.commit()?;
            }
            unknown => return Err(StoreError::UnknownVersion(unknown)),
        }
        Ok(Self {
            connection,
            synced: None,
            #[cfg(test)]
            commits_left: None,
            #[cfg(test)]
            disk_full: false,
        })
    }

    /// Runs a transaction that is on disk when this returns, if `sync` asks for
    /// it or the last sync is too long ago.
    fn commit<T>(
        &mut self,
        time: Timestamp,
        sync: bool,
        write: impl FnOnce(&Transaction) -> Result<T>,
    ) -> Result<T> {
        let sync = sync
            || self
                .synced
                .is_none_or(|synced| time.abs_diff(synced) >= MAX_UNSYNCED_MS);
        self.connection
            .pragma_update(None, "synchronous", if sync { "FULL" } else { "NORMAL" })?;
        let before = self.connection.total_changes();
        // It waits for other writers now. One that begins with a look and writes
        // later would fail if somebody else wrote in between.
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let value = write(&transaction)?;
        #[cfg(test)]
        if self.disk_full {
            return Err(StoreError::Corrupt("the test has filled the disk".into()));
        }
        transaction.commit()?;
        // SQLite does not sync a transaction that changed nothing.
        if sync && self.connection.total_changes() != before {
            self.synced = Some(time);
        }
        #[cfg(test)]
        if let Some(left) = &mut self.commits_left {
            *left -= 1;
            if *left == 0 {
                self.commits_left = None;
                return Err(StoreError::Corrupt("the test ends the program here".into()));
            }
        }
        Ok(value)
    }

    /// Returns `false` if there is a deployment with this id already.
    pub(crate) fn create(&mut self, id: &str, record: &Record) -> Result<bool> {
        insert_deployment(&self.connection, id, record)
    }

    pub(crate) fn record(&self, id: &str) -> Result<Option<Record>> {
        let row = self
            .connection
            .query_row(
                "SELECT component_hash, manifest_hash, params, status, running_since, state, view
                 FROM deployments WHERE id = ?1",
                [id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get(2)?,
                        row.get::<_, String>(3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get(6)?,
                    ))
                },
            )
            .optional()?;
        let Some((component, manifest, params, status, running_since, state, view)) = row else {
            return Ok(None);
        };
        let hash = |text: String| Hash::try_from(text).map_err(|error| corrupt(&error));
        Ok(Some(Record {
            component_hash: hash(component)?,
            manifest_hash: hash(manifest)?,
            params,
            status: from_json(&status)?,
            running_since: from_sql(running_since)?,
            state,
            view,
        }))
    }

    /// Position and time of the latest event.
    pub(crate) fn last(&self, id: &str) -> Result<Option<(u64, Timestamp)>> {
        self.connection
            .prepare_cached(
                "SELECT seq, time FROM events WHERE deployment = ?1 ORDER BY seq DESC LIMIT 1",
            )?
            .query_row([id], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()?
            .map(|(seq, time)| Ok((from_sql(seq)?, from_sql(time)?)))
            .transpose()
    }

    pub(crate) fn timers(&self, id: &str) -> Result<Vec<Timer>> {
        self.connection
            .prepare_cached("SELECT id, at FROM timers WHERE deployment = ?1 ORDER BY at, id")?
            .query_map([id], |row| Ok((row.get::<_, String>(0)?, row.get(1)?)))?
            .map(|row| {
                let (id, at) = row?;
                Ok(Timer {
                    id: TimerId::try_from(id).map_err(|error| corrupt(&error))?,
                    at: from_sql(at)?,
                })
            })
            .collect()
    }

    /// Writes an event and what follows from it at once. Returns `false`, and
    /// writes nothing, if the log has it already.
    ///
    /// `command` is what asked for the event. It may be refused here.
    pub(crate) fn append(
        &mut self,
        id: &str,
        event: &Event,
        identity: Option<&str>,
        status: Status,
        command: Option<Mandate>,
    ) -> Result<Result<bool, Refusal>> {
        let (seq, time) = (to_sql(event.seq)?, to_sql(event.time)?);
        let payload = to_json(&event.payload)?;
        // The user was told that it started or stopped.
        let sync = matches!(
            event.payload,
            EventPayload::Start(_) | EventPayload::Stop(_)
        );
        self.commit(event.time, sync, |transaction| {
            if let Some(command) = &command
                && !command.is_by_a_phone(transaction)?
            {
                return Ok(Err(Refusal::PhoneNotPinned));
            }
            let inserted = transaction
                .prepare_cached(
                    "INSERT INTO events VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT (deployment, identity) DO NOTHING",
                )?
                .execute(params![id, seq, time, payload, identity])?;
            if inserted == 0 {
                return Ok(Ok(false));
            }
            match &event.payload {
                // Gone from now on: a crash must not deliver it again.
                EventPayload::TimerFired(timer) | EventPayload::TimerMissed(timer) => {
                    transaction
                        .prepare_cached("DELETE FROM timers WHERE deployment = ?1 AND id = ?2")?
                        .execute(params![id, timer.id.as_str()])?;
                }
                EventPayload::Start(_) => {
                    transaction.execute(
                        "UPDATE deployments SET status = ?2, running_since = ?3 WHERE id = ?1",
                        params![id, to_json(&status)?, time],
                    )?;
                }
                EventPayload::Stop(_) => {
                    transaction.execute(
                        "UPDATE deployments SET status = ?2 WHERE id = ?1",
                        params![id, to_json(&status)?],
                    )?;
                }
                _ => {}
            }
            if let Some(command) = &command {
                accept(transaction, command.id)?;
            }
            Ok(Ok(true))
        })
    }

    /// Writes the outcome of an event, the new state and the changed timers at
    /// once. `state` is `None` when the evaluation failed.
    pub(crate) fn settle(
        &mut self,
        id: &str,
        event: &Event,
        outcome: &Outcome,
        state: Option<&[u8]>,
        view: Option<&str>,
    ) -> Result<Option<Status>> {
        let seq = to_sql(event.seq)?;
        let json = to_json(outcome)?;
        let intents = outcome.intents();
        let managed = if matches!(outcome.control(), Some(Control::End { .. })) {
            self.ledger(id)?.is_some()
        } else {
            false
        };
        let status = outcome.status(managed);
        let sync = status.is_some() || intents.iter().any(Intent::is_outward);
        self.commit(event.time, sync, |transaction| {
            transaction
                .prepare_cached("INSERT INTO outcomes VALUES (?1, ?2, ?3)")?
                .execute(params![id, seq, json])?;
            if let Some(state) = state {
                transaction
                    .prepare_cached("UPDATE deployments SET state = ?2, view = coalesce(?3, view) WHERE id = ?1")?
                    .execute(params![id, state, view])?;
            }
            if let Some(status) = status {
                transaction.execute(
                    "UPDATE deployments SET status = ?2 WHERE id = ?1",
                    params![id, to_json(&status)?],
                )?;
            }
            for intent in intents {
                match intent {
                    Intent::SetTimer(timer) => {
                        transaction
                            .prepare_cached("INSERT OR REPLACE INTO timers VALUES (?1, ?2, ?3)")?
                            .execute(params![id, timer.id.as_str(), to_sql(timer.at)?])?;
                    }
                    Intent::CancelTimer(timer) => {
                        transaction
                            .prepare_cached("DELETE FROM timers WHERE deployment = ?1 AND id = ?2")?
                            .execute(params![id, timer.as_str()])?;
                    }
                    _ => {}
                }
            }
            Ok(status)
        })
    }

    /// The log of a deployment after a position, oldest first.
    pub fn log(&self, id: &str, after: u64) -> Result<Vec<LogEntry>> {
        self.connection
            .prepare_cached(
                "SELECT seq, time, payload, outcome
                 FROM events LEFT JOIN outcomes USING (deployment, seq)
                 WHERE deployment = ?1 AND seq > ?2 ORDER BY seq",
            )?
            .query_map(params![id, to_sql(after)?], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })?
            .map(|row| {
                let (seq, time, payload, outcome) = row?;
                Ok(LogEntry {
                    event: Event {
                        seq: from_sql(seq)?,
                        time: from_sql(time)?,
                        payload: from_json(&payload)?,
                    },
                    outcome: outcome.map(|json| from_json(&json)).transpose()?,
                })
            })
            .collect()
    }

    /// Events that were written but not settled, oldest first.
    pub(crate) fn unsettled(&self, id: &str) -> Result<Vec<Event>> {
        let settled = self
            .connection
            .query_row(
                "SELECT max(seq) FROM outcomes WHERE deployment = ?1",
                [id],
                |row| row.get::<_, Option<i64>>(0),
            )?
            .map_or(Ok(0), from_sql)?;
        Ok(self
            .log(id, settled)?
            .into_iter()
            .map(|entry| entry.event)
            .collect())
    }
}

fn insert_deployment(connection: &Connection, id: &str, record: &Record) -> Result<bool> {
    let inserted = connection.execute(
        "INSERT INTO deployments VALUES
         (:id, :component_hash, :manifest_hash, :params, :status, :running_since, :state, :view)
         ON CONFLICT DO NOTHING",
        named_params! {
            ":id": id,
            ":component_hash": record.component_hash.to_string(),
            ":manifest_hash": record.manifest_hash.to_string(),
            ":params": record.params,
            ":status": to_json(&record.status)?,
            ":running_since": to_sql(record.running_since)?,
            ":state": record.state,
            ":view": record.view,
        },
    )?;
    Ok(inserted == 1)
}

/// SQLite has no unsigned 64-bit integers.
fn to_sql(number: u64) -> Result<i64> {
    i64::try_from(number).map_err(|error| corrupt(&error))
}

fn from_sql(number: i64) -> Result<u64> {
    u64::try_from(number).map_err(|error| corrupt(&error))
}

fn to_json(value: &impl Serialize) -> Result<String> {
    serde_json::to_string(value).map_err(|error| corrupt(&error))
}

fn from_json<T: DeserializeOwned>(json: &str) -> Result<T> {
    serde_json::from_str(json).map_err(|error| corrupt(&error))
}

fn corrupt(error: &dyn fmt::Display) -> StoreError {
    StoreError::Corrupt(error.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn append(store: &mut Store, event: &Event) {
        let appended = store.append("test", event, None, Status::Running, None);
        assert_eq!(appended.unwrap(), Ok(true));
    }

    /// Settles the first event of a deployment with these intents, and tells
    /// whether that was synced.
    fn is_synced(intents: Vec<Intent>) -> bool {
        let mut store = Store::in_memory().unwrap();
        let hash = Hash::of(b"");
        let record = Record {
            component_hash: hash,
            manifest_hash: hash,
            params: "{}".into(),
            status: Status::Running,
            running_since: 0,
            state: Vec::new(),
            view: None,
        };
        assert!(store.create("test", &record).unwrap());
        let event = Event {
            seq: 1,
            time: 1000,
            payload: EventPayload::TimerFired(Timer {
                id: "timer".parse().unwrap(),
                at: 1000,
            }),
        };
        append(&mut store, &event);
        assert_eq!(store.synced, Some(1000), "the first write always is");

        let event = Event {
            seq: 2,
            time: 1000 + MAX_UNSYNCED_MS - 1,
            ..event
        };
        append(&mut store, &event);
        assert_eq!(store.synced, Some(1000), "an event can wait");
        store
            .settle(
                "test",
                &event,
                &Outcome::Evaluated(intents),
                Some(b"state"),
                None,
            )
            .unwrap();
        store.synced == Some(event.time)
    }

    #[test]
    fn what_goes_outside_is_synced_first() {
        let timer = Timer {
            id: "timer".parse().unwrap(),
            at: 1_000_000,
        };
        let cancel = keeper_events::CancelOrder {
            key: "cancel".parse().unwrap(),
            order: "order".parse().unwrap(),
        };
        assert!(!is_synced(vec![]));
        assert!(!is_synced(vec![Intent::SetTimer(timer.clone())]));
        assert!(is_synced(vec![
            Intent::SetTimer(timer),
            Intent::CancelOrder(cancel)
        ]));
    }

    #[test]
    fn a_log_of_another_version_is_left_alone() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("keeper.db");
        drop(Store::open(&path).unwrap());
        drop(Store::open(&path).unwrap());

        let connection = Connection::open(&path).unwrap();
        connection
            .pragma_update(None, "user_version", 1000)
            .unwrap();
        drop(connection);
        assert!(matches!(
            Store::open(&path),
            Err(StoreError::UnknownVersion(1000))
        ));
    }
}
