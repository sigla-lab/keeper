//! The deterministic core: one deployment of a strategy, driven by events.
//!
//! For each event:
//!
//! 1. the event is written to the log;
//! 2. the strategy is evaluated;
//! 3. the new state, the intents and the timers are written in one transaction;
//! 4. the caller gets the intents, and may carry them out.
//!
//! A crash after step 1 is made up for: the log shows which event has no outcome
//! yet, and evaluating it later gives what it would have given then. A crash
//! after step 3 leaves the intents in the log, for the ledger to pick up.
//!
//! There is no clock in here. The caller says what time it is, and it makes no
//! difference whether that is true: a backtest runs through the same code.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use keeper_events::{
    Event, EventPayload, Intent, Start, StartCause, StopCause, Timer, TimerId, Timestamp,
};

use crate::cloid::Tag;
use crate::engine::{By, Refusal};
use crate::envelope::Envelope;
use crate::host::{Failure, HostError, Strategy};
use crate::ledger::Ledger;
use crate::manifest::{Declared, InvalidParams, Manifest};
use crate::package::Hash;
use crate::store::{Mandate, Outcome, Record, Status, Store, StoreError};

/// How late a timer may be delivered and still count as on time.
///
/// A program that is running can be this late: in SIG-351, a sync of the disk was
/// seen to take 10 seconds and compiling a strategy 3. A program that was not
/// running, on a machine that was asleep, is usually later. 30 seconds is also
/// half of the shortest interval of `strategies/dca`, so a purchase is never made
/// closer to the next one than to its own time.
///
/// An interim value like the others from that run, to be reviewed with them.
pub const TIMER_GRACE_MS: u64 = 30_000;

#[derive(Debug)]
pub enum Error {
    Store(StoreError),
    Host(HostError),
    Params(InvalidParams),
    /// `init` did not accept the parameters.
    Refused(Failure),
    /// There is a deployment with this id already.
    Exists,
    /// There is no deployment with this id.
    Unknown,
    /// The deployment was made with another version of the strategy.
    OtherStrategy {
        expected: Hash,
        found: Hash,
    },
    /// The caller may not feed this event, or not now.
    Unexpected(String),
    /// What was asked for is not allowed, or not now. Nothing changed.
    NotAllowed(Refusal),
    /// A number that nobody can calculate with. Nothing changed.
    ImplausibleNumber(String),
    /// The time does not fit into the log.
    TimeOutOfRange(Timestamp),
    /// Replaying the log led somewhere else. This is a bug, or the log was
    /// changed.
    Diverged {
        /// `None` if only the final state differs.
        seq: Option<u64>,
    },
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => error.fmt(f),
            Self::Host(error) => error.fmt(f),
            Self::Params(error) => error.fmt(f),
            Self::Refused(failure) => write!(f, "the strategy refuses the parameters: {failure}"),
            Self::Exists => f.write_str("the deployment exists already"),
            Self::Unknown => f.write_str("there is no such deployment"),
            Self::OtherStrategy { expected, found } => write!(
                f,
                "the deployment belongs to the strategy {expected}, not to {found}"
            ),
            Self::Unexpected(reason) => write!(f, "unexpected event: {reason}"),
            Self::NotAllowed(refusal) => refusal.fmt(f),
            Self::ImplausibleNumber(what) => {
                write!(
                    f,
                    "Hyperliquid reported a number that cannot be right: {what}"
                )
            }
            Self::TimeOutOfRange(time) => write!(f, "{time} is not a time"),
            Self::Diverged { seq: Some(seq) } => {
                write!(f, "the replay differs from the log at event {seq}")
            }
            Self::Diverged { seq: None } => f.write_str("the replay led to another state"),
        }
    }
}

impl std::error::Error for Error {}

impl From<StoreError> for Error {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

impl From<HostError> for Error {
    fn from(error: HostError) -> Self {
        Self::Host(error)
    }
}

impl From<Refusal> for Error {
    fn from(refusal: Refusal) -> Self {
        Self::NotAllowed(refusal)
    }
}

impl From<InvalidParams> for Error {
    fn from(error: InvalidParams) -> Self {
        Self::Params(error)
    }
}

/// An event that was dealt with, and what came of it. All of it is in the log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Step {
    pub event: Event,
    pub outcome: Outcome,
}

/// One deployment of a strategy.
///
/// Holds a copy of what the [`Store`] has, so there must be only one of these per
/// deployment.
///
/// After an error, call [`Deployment::poll`] until it succeeds. It picks up from
/// what is in the store, and also returns the steps that were done before the
/// error. An event that was being fed may or may not have been taken in: feed it
/// again, or look at [`Deployment::status`] if it was a start or a stop.
pub struct Deployment {
    id: String,
    strategy: Arc<Strategy>,
    params: String,
    declared: Declared,
    status: Status,
    running_since: Timestamp,
    /// Position and time of the latest event.
    last: (u64, Timestamp),
    state: Vec<u8>,
    view: Option<String>,
    timers: BTreeMap<TimerId, Timestamp>,
    /// Events that are in the log but were not evaluated yet.
    unsettled: Vec<Event>,
    /// Steps that are done but were not returned yet.
    done: Vec<Step>,
    /// Position of the latest event whose step was returned.
    returned: u64,
    /// There was an error, so the store may have more than this copy.
    stale: bool,
}

impl Deployment {
    /// Makes a new deployment. It does nothing before it is fed a `Start`.
    ///
    /// `params` has to be complete, see
    /// [`Manifest::complete_params`](crate::manifest::Manifest::complete_params).
    pub fn create(
        store: &mut Store,
        id: &str,
        strategy: Arc<Strategy>,
        params: &str,
    ) -> Result<Self, Error> {
        strategy.manifest.declared(params)?;
        strategy.check(params)?.map_err(Error::Refused)?;
        let created = store.create(
            id,
            &Record {
                component_hash: strategy.component_hash,
                manifest_hash: strategy.manifest_hash,
                params: params.to_owned(),
                status: Status::New,
                running_since: 0,
                state: Vec::new(),
                view: None,
            },
        )?;
        if !created {
            return Err(Error::Exists);
        }
        Self::open(store, id, strategy)
    }

    /// Makes a new deployment that has a ledger, together with its start. Call
    /// [`Deployment::poll`] next.
    pub(crate) fn start(
        store: &mut Store,
        (by, id): (By, &str),
        strategy: Arc<Strategy>,
        params: &str,
        now: Timestamp,
        start: Start,
        approved: (&Envelope, &Ledger),
    ) -> Result<(Self, Tag), Error> {
        check_markets(&strategy.manifest.declared(params)?, &start)?;
        strategy.check(params)?.map_err(Error::Refused)?;
        let record = Record {
            component_hash: strategy.component_hash,
            manifest_hash: strategy.manifest_hash,
            params: params.to_owned(),
            status: Status::Running,
            running_since: now,
            state: Vec::new(),
            view: None,
        };
        let event = Event {
            seq: 1,
            time: now,
            payload: EventPayload::Start(start),
        };
        let tag = store.start(by, id, &record, approved, &event)??;
        Ok((Self::open(store, id, strategy)?, tag))
    }

    /// Continues a deployment after a restart. Call [`Deployment::poll`] next:
    /// it finishes the event that was interrupted, if there was one.
    pub fn open(store: &Store, id: &str, strategy: Arc<Strategy>) -> Result<Self, Error> {
        let record = store.record(id)?.ok_or(Error::Unknown)?;
        for (expected, found) in [
            (record.component_hash, strategy.component_hash),
            (record.manifest_hash, strategy.manifest_hash),
        ] {
            if expected != found {
                return Err(Error::OtherStrategy { expected, found });
            }
        }
        let last = store.last(id)?.unwrap_or_default();
        let unsettled = store.unsettled(id)?;
        Ok(Self {
            id: id.to_owned(),
            declared: strategy.manifest.declared(&record.params)?,
            strategy,
            params: record.params,
            status: record.status,
            running_since: record.running_since,
            last,
            state: record.state,
            view: record.view,
            timers: store
                .timers(id)?
                .into_iter()
                .map(|timer| (timer.id, timer.at))
                .collect(),
            returned: unsettled.first().map_or(last.0, |event| event.seq - 1),
            unsettled,
            done: Vec::new(),
            stale: false,
        })
    }

    #[must_use]
    pub const fn status(&self) -> Status {
        self.status
    }

    #[must_use]
    pub fn manifest(&self) -> &Manifest {
        &self.strategy.manifest
    }

    /// The markets, channels and intents of the manifest with these parameters.
    #[must_use]
    pub const fn declared(&self) -> &Declared {
        &self.declared
    }

    /// The time of the latest event. No later event is ever given an earlier time,
    /// whatever the clock says.
    #[must_use]
    pub const fn last_time(&self) -> Timestamp {
        self.last.1
    }

    /// The text the strategy gets.
    #[must_use]
    pub fn params(&self) -> &str {
        &self.params
    }

    /// The end of the log, including a possible write after a storage error.
    #[must_use]
    pub fn end_of_log(&self) -> u64 {
        // If writing an event failed, it may be there all the same.
        self.last.0 + u64::from(self.stale)
    }

    /// Puts a timer back that was delivered in vain, unless there is another one
    /// with its id by now. Only while paused: the next start reports it as
    /// missed.
    pub(crate) fn restore_timer(&mut self, store: &mut Store, timer: &Timer) -> Result<(), Error> {
        store.restore_timer(&self.id, timer)?;
        self.timers.entry(timer.id.clone()).or_insert(timer.at);
        Ok(())
    }

    /// What the latest successful evaluation returned.
    #[must_use]
    pub fn state(&self) -> &[u8] {
        &self.state
    }

    /// The last valid JSON view, unchanged from the strategy's output.
    #[must_use]
    pub fn view(&self) -> Option<&str> {
        self.view.as_deref()
    }

    /// When [`Deployment::poll`] has something to do next. `None` if it has to be
    /// woken up by an event.
    #[must_use]
    pub fn next_timer(&self) -> Option<Timestamp> {
        self.due().map(|timer| timer.at)
    }

    /// Deals with everything that is due at `now`.
    pub fn poll(&mut self, store: &mut Store, now: Timestamp) -> Result<Vec<Step>, Error> {
        self.attempt(store, |this, store| this.run_timers(store, now))
    }

    /// Takes in an event at `now`, after the timers that are due.
    ///
    /// Drops market data while the deployment is not running, and anything from
    /// Hyperliquid that the log has already.
    pub fn handle(
        &mut self,
        store: &mut Store,
        now: Timestamp,
        payload: EventPayload,
    ) -> Result<Vec<Step>, Error> {
        if matches!(payload, EventPayload::Reconciled { .. }) {
            return Err(Error::Unexpected(
                "the engine records its own comparisons".into(),
            ));
        }
        if matches!(payload, EventPayload::Liquidation(_)) {
            return Err(Error::Unexpected(
                "liquidations come from the simulated exchange".into(),
            ));
        }
        self.take_in(store, now, payload, None)
    }

    pub(crate) fn reconciled(
        &mut self,
        store: &mut Store,
        now: Timestamp,
        payload: EventPayload,
    ) -> Result<Vec<Step>, Error> {
        self.take_in(store, now, payload, None)
    }

    pub(crate) fn liquidate(
        &mut self,
        store: &mut Store,
        now: Timestamp,
        exit: keeper_events::Liquidation,
    ) -> Result<Vec<Step>, Error> {
        self.take_in(store, now, EventPayload::Liquidation(exit), None)
    }

    /// Takes in a start that ends a pause. `command` is what asked for it, and is noted
    /// together with the event.
    pub(crate) fn resume(
        &mut self,
        store: &mut Store,
        now: Timestamp,
        start: EventPayload,
        command: Option<Mandate>,
    ) -> Result<Vec<Step>, Error> {
        self.take_in(store, now, start, command)
    }

    fn take_in(
        &mut self,
        store: &mut Store,
        now: Timestamp,
        payload: EventPayload,
        command: Option<Mandate>,
    ) -> Result<Vec<Step>, Error> {
        let is_market_data = matches!(
            payload,
            EventPayload::CandleClosed(_) | EventPayload::Quote(_)
        );
        self.attempt(store, |this, store| {
            this.check(&payload)?;
            this.run_timers(store, now)?;
            if this.status == Status::Running || !is_market_data {
                this.record(store, now, payload, command)?;
                this.settle(store)?;
                // After a start, the timers that went off during the pause.
                this.run_timers(store, now)?;
            }
            Ok(())
        })
    }

    /// Runs `work` and returns the steps that are done by then.
    fn attempt(
        &mut self,
        store: &mut Store,
        work: impl FnOnce(&mut Self, &mut Store) -> Result<(), Error>,
    ) -> Result<Vec<Step>, Error> {
        if self.stale {
            let mut fresh = Self::open(store, &self.id, self.strategy.clone())?;
            fresh.returned = self.returned;
            fresh.done = store
                .log(&self.id, self.returned)?
                .into_iter()
                .filter_map(|entry| {
                    Some(Step {
                        event: entry.event,
                        outcome: entry.outcome?,
                    })
                })
                .collect();
            *self = fresh;
        }
        self.stale = true;
        work(self, store)?;
        self.stale = false;
        self.returned = self
            .done
            .last()
            .map_or(self.returned, |step| step.event.seq);
        Ok(std::mem::take(&mut self.done))
    }

    fn run_timers(&mut self, store: &mut Store, now: Timestamp) -> Result<(), Error> {
        let now = self.advance(now)?;
        self.settle(store)?;
        while let Some(timer) = self.due().filter(|timer| timer.at <= now) {
            // Whoever was paused when the time came has missed it, however short
            // the pause.
            let missed = timer.at < self.running_since || now - timer.at > TIMER_GRACE_MS;
            let payload = if missed {
                EventPayload::TimerMissed(timer)
            } else {
                EventPayload::TimerFired(timer)
            };
            self.record(store, now, payload, None)?;
            self.settle(store)?;
        }
        Ok(())
    }

    /// Replays the whole log and checks that it leads to the same intents and
    /// the same state.
    ///
    /// Evaluations that failed are not repeated. That they failed is in the log,
    /// and depends on limits that may be different today.
    pub fn verify(&self, store: &Store) -> Result<(), Error> {
        let mut state = Vec::new();
        let mut view = None;
        for entry in store.log(&self.id, 0)? {
            let Some(outcome @ (Outcome::Evaluated(_) | Outcome::Controlled { .. })) =
                entry.outcome
            else {
                continue;
            };
            let output = self
                .strategy
                .evaluate_again(&self.params, &self.declared, &state, &entry.event)?
                .ok()
                .filter(|output| {
                    outcome.intents() == output.intents
                        && outcome.control() == output.control.as_ref()
                })
                .ok_or(Error::Diverged {
                    seq: Some(entry.event.seq),
                })?;
            state = output.state;
            view = output.view.or(view);
        }
        if state == self.state && view == self.view {
            Ok(())
        } else {
            Err(Error::Diverged { seq: None })
        }
    }

    /// The timer that goes off first. None do unless the deployment is running.
    fn due(&self) -> Option<Timer> {
        if self.status != Status::Running {
            return None;
        }
        self.timers
            .iter()
            .min_by_key(|(id, at)| (**at, *id))
            .map(|(id, at)| Timer {
                id: id.clone(),
                at: *at,
            })
    }

    /// The time of the next event: `now`, but never before the latest one.
    fn advance(&self, now: Timestamp) -> Result<Timestamp, Error> {
        if i64::try_from(now).is_err() {
            return Err(Error::TimeOutOfRange(now));
        }
        Ok(now.max(self.last.1))
    }

    /// Whether the caller may feed this now.
    fn check(&self, payload: &EventPayload) -> Result<(), Error> {
        let unexpected = |reason: String| Err(Error::Unexpected(reason));
        match (payload, self.status) {
            (EventPayload::Start(start), status) => {
                match (start.cause, status) {
                    (StartCause::Deployed, Status::New) | (StartCause::Resumed, Status::Paused) => {
                    }
                    (cause, status) => {
                        return unexpected(format!(
                            "start ({cause:?}) while the deployment is {status:?}"
                        ));
                    }
                }
                check_markets(&self.declared, start)
            }
            (_, Status::New) => unexpected("the deployment has not started".into()),
            (EventPayload::Stop(StopCause::Paused), Status::Running)
            | (EventPayload::Stop(StopCause::Ended), Status::Running | Status::Paused) => Ok(()),
            (EventPayload::Stop(cause), status) => unexpected(format!(
                "stop ({cause:?}) while the deployment is {status:?}"
            )),
            (EventPayload::CandleClosed(candle), _)
                if !self.declared.wants_candles(&candle.market, candle.interval) =>
            {
                unexpected(format!(
                    "the manifest does not ask for {} candles of {}",
                    candle.interval, candle.market
                ))
            }
            (EventPayload::Quote(quote), _) if !self.declared.wants_quotes(&quote.market) => {
                unexpected(format!(
                    "the manifest does not ask for quotes of {}",
                    quote.market
                ))
            }
            (EventPayload::TimerFired(_) | EventPayload::TimerMissed(_), _) => {
                unexpected("timers come from the engine itself".into())
            }
            _ => Ok(()),
        }
    }

    /// Writes an event to the log, unless it is there already.
    fn record(
        &mut self,
        store: &mut Store,
        now: Timestamp,
        payload: EventPayload,
        command: Option<Mandate>,
    ) -> Result<(), Error> {
        let event = Event {
            seq: self.last.0 + 1,
            time: self.advance(now)?,
            payload,
        };
        let status = match &event.payload {
            EventPayload::Start(_) => Status::Running,
            EventPayload::Stop(StopCause::Paused) => Status::Paused,
            EventPayload::Stop(StopCause::Ended) => Status::Ended,
            _ => self.status,
        };
        if !store.append(
            &self.id,
            &event,
            identity(&event.payload).as_deref(),
            status,
            command,
        )?? {
            return Ok(());
        }

        self.last = (event.seq, event.time);
        self.status = status;
        match &event.payload {
            EventPayload::Start(_) => self.running_since = event.time,
            EventPayload::TimerFired(timer) | EventPayload::TimerMissed(timer) => {
                self.timers.remove(&timer.id);
            }
            _ => {}
        }
        self.unsettled.push(event);
        Ok(())
    }

    /// Evaluates the events that have no outcome yet.
    fn settle(&mut self, store: &mut Store) -> Result<(), Error> {
        while let Some(event) = self.unsettled.first() {
            // A settlement belongs to the engine. Reports and the terminal stop
            // must reach the ledger even when the strategy itself is broken.
            let ending = self.status != Status::Running
                && store
                    .ledger(&self.id)?
                    .is_some_and(|(_, _, ledger)| ledger.ending.is_some());
            if matches!(event.payload, EventPayload::Liquidation(_))
                || ending
                || self.status == Status::Ended
                    && !matches!(event.payload, EventPayload::Stop(StopCause::Ended))
            {
                store.settle(&self.id, event, &Outcome::Skipped, None, None)?;
                self.done.push(Step {
                    event: self.unsettled.remove(0),
                    outcome: Outcome::Skipped,
                });
                continue;
            }
            let (outcome, state, view) =
                match self
                    .strategy
                    .evaluate(&self.params, &self.declared, &self.state, event)?
                {
                    Ok(output) => {
                        let outcome = match output.control {
                            Some(control) => Outcome::Controlled {
                                intents: output.intents,
                                control,
                            },
                            None => Outcome::Evaluated(output.intents),
                        };
                        (outcome, Some(output.state), output.view)
                    }
                    Err(failure) => (Outcome::Failed(failure), None, None),
                };
            let status =
                store.settle(&self.id, event, &outcome, state.as_deref(), view.as_deref())?;
            if let Some(status) = status {
                self.status = status;
            }
            if view.is_some() {
                self.view = view;
            }

            if let Some(state) = state {
                self.state = state;
            }
            for intent in outcome.intents() {
                match intent {
                    Intent::SetTimer(timer) => {
                        self.timers.insert(timer.id.clone(), timer.at);
                    }
                    Intent::CancelTimer(id) => {
                        self.timers.remove(id);
                    }
                    _ => {}
                }
            }
            self.done.push(Step {
                event: self.unsettled.remove(0),
                outcome,
            });
        }
        Ok(())
    }
}

/// Whether a start describes every market the strategy trades.
fn check_markets(declared: &Declared, start: &Start) -> Result<(), Error> {
    for info in &start.markets {
        if let Some(price) = info.mark_price {
            crate::bounds::check_number("mark price", price).map_err(Error::ImplausibleNumber)?;
            if price <= keeper_events::Decimal::ZERO {
                return Err(Error::ImplausibleNumber(format!("mark price {price}")));
            }
        }
    }
    for entry in &declared.markets {
        if !start.markets.iter().any(|info| info.market == entry.market) {
            return Err(Error::Unexpected(format!(
                "start does not describe the market {}",
                entry.market
            )));
        }
    }
    Ok(())
}

/// What makes two reports the same event. After a lost connection, whatever
/// happened in between is asked for again, and overlaps with what is known.
fn identity(payload: &EventPayload) -> Option<String> {
    match payload {
        EventPayload::CandleClosed(candle) => Some(format!(
            "candle {} {} {}",
            candle.market, candle.interval, candle.open_time
        )),
        EventPayload::IntentResult(result) => Some(format!("result {}", result.key)),
        // An order ends once. Before that it can be open several times, because
        // every modification is reported.
        EventPayload::OrderUpdate(update) if update.status.is_final() => {
            Some(format!("order {} final", update.order))
        }
        EventPayload::OrderUpdate(update) => Some(format!(
            "order {} {:?} {} {}",
            update.order,
            update.status,
            update.time,
            keeper_events::decimal::text(update.remaining_size)
        )),
        // The order is part of it because a strategy can trade with itself, and
        // then both sides have the same trade id.
        EventPayload::Fill(fill) => Some(format!("fill {} {}", fill.order, fill.trade_id)),
        EventPayload::Liquidation(exit) => {
            Some(format!("liquidation {} {}", exit.market, exit.trade_id))
        }
        EventPayload::Funding(funding) => {
            Some(format!("funding {} {}", funding.market, funding.time))
        }
        EventPayload::Reconciled { .. }
        | EventPayload::Start(_)
        | EventPayload::Stop(_)
        | EventPayload::Quote(_)
        | EventPayload::TimerFired(_)
        | EventPayload::TimerMissed(_) => None,
    }
}

#[cfg(test)]
mod tests;
