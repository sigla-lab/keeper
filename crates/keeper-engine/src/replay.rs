//! Runs a deployment on a made-up clock, from a file of events.
//!
//! The file has one JSON value per line. Empty lines are skipped.
//!
//! - `{"event":{"time":…,"payload":{"candle-closed":{…}}}}` is something that
//!   happened. The payload is an [`EventPayload`]. Timers are not in the file:
//!   the strategy sets them and they go off by themselves.
//! - `{"funding-rate":{"time":…,"market":"BTC","oracle_price":"88000","rate":"0.0000125"}}`
//!   settles an hourly rate in a simulation. A settled payment still uses
//!   `event` with a `funding` payload.
//! - `{"offline":{"from":…,"until":…}}` is a time in which Keeper was not
//!   running, or the machine was asleep.
//!
//! Times never go backwards.

use std::fmt;

use keeper_events::{Decimal, EventPayload, Timestamp, decimal};
use serde::Deserialize;

use crate::deployment::{Deployment, Error, Step};
use crate::store::Store;

/// One line of the file.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub enum Input {
    Event {
        time: Timestamp,
        payload: EventPayload,
    },
    FundingRate {
        time: Timestamp,
        market: String,
        #[serde(with = "decimal")]
        oracle_price: Decimal,
        #[serde(with = "decimal")]
        rate: Decimal,
    },
    Offline {
        from: Timestamp,
        until: Timestamp,
    },
}

#[derive(Debug)]
pub enum ReplayError {
    Json(serde_json::Error),
    /// The times of the file go backwards.
    Backwards {
        before: Timestamp,
        time: Timestamp,
    },
    Deployment(Error),
}

impl fmt::Display for ReplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(error) => error.fmt(f),
            Self::Backwards { before, time } => write!(f, "{time} comes after {before}"),
            Self::Deployment(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for ReplayError {}

impl From<Error> for ReplayError {
    fn from(error: Error) -> Self {
        Self::Deployment(error)
    }
}

/// The made-up clock.
#[derive(Clone, Copy, Debug, Default)]
pub struct Replay {
    now: Timestamp,
}

impl Replay {
    /// Runs one line of the file. Returns nothing for an empty one.
    pub fn line(
        &mut self,
        deployment: &mut Deployment,
        store: &mut Store,
        line: &str,
    ) -> Result<Vec<Step>, ReplayError> {
        if line.trim().is_empty() {
            return Ok(Vec::new());
        }
        let input = serde_json::from_str(line).map_err(ReplayError::Json)?;
        self.input(deployment, store, input)
    }

    /// Runs one input, after the timers that go off before it.
    pub fn input(
        &mut self,
        deployment: &mut Deployment,
        store: &mut Store,
        input: Input,
    ) -> Result<Vec<Step>, ReplayError> {
        match input {
            Input::Event { time, payload } => {
                let mut steps = self.run_until(deployment, store, time)?;
                steps.extend(deployment.handle(store, time, payload)?);
                Ok(steps)
            }
            Input::FundingRate { .. } => Err(ReplayError::Deployment(Error::Unexpected(
                "a funding rate needs a simulated position".into(),
            ))),
            Input::Offline { from, until } => {
                let mut steps = self.run_until(deployment, store, from)?;
                self.set(until)?;
                steps.extend(deployment.poll(store, until)?);
                Ok(steps)
            }
        }
    }

    /// Lets the clock run. Every timer goes off exactly on time.
    fn run_until(
        &mut self,
        deployment: &mut Deployment,
        store: &mut Store,
        time: Timestamp,
    ) -> Result<Vec<Step>, ReplayError> {
        let before = self.now;
        self.set(time)?;
        // Finishes what an earlier run was interrupted in.
        let mut steps = deployment.poll(store, before)?;
        while let Some(at) = deployment.next_timer().filter(|at| *at <= time) {
            steps.extend(deployment.poll(store, at)?);
        }
        Ok(steps)
    }

    fn set(&mut self, time: Timestamp) -> Result<(), ReplayError> {
        if time < self.now {
            return Err(ReplayError::Backwards {
                before: self.now,
                time,
            });
        }
        self.now = time;
        Ok(())
    }
}
