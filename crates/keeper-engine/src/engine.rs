//! Carries out what strategies want: through the gate, into the ledger, out to
//! Hyperliquid, and the outcome back to the strategy.
//!
//! The [`Engine`] opens no connection. Whoever drives it does this, over and
//! over:
//!
//! 1. Tell it what happened: [`Engine::handle`], and [`Engine::poll`] when
//!    [`Engine::next_timer`] is due.
//! 2. Take [`Engine::next_request`] until there is none, send each of them **once**
//!    and tell how it ended: [`Engine::answered`].
//! 3. Look up every write in [`Engine::unresolved`] by its id and tell what became
//!    of it, again with [`Engine::answered`].
//!
//! # Nothing is sent twice, and nothing gets lost
//!
//! | The program ends | Then the ledger says | After the restart |
//! |---|---|---|
//! | before the intent is in the event log | nothing | the event is evaluated again |
//! | before the ledger has read the intent | nothing, and its cursor is behind | it reads on from the cursor |
//! | before the request is handed out | `pending` | it is sent for the first time |
//! | while it is being sent | `submitted` | it is looked up and never sent again |
//! | before the strategy hears of the outcome | `settled` | the strategy is told |
//!
//! `submitted` is on disk before the request is handed out. So "was it sent?" has
//! a wrong answer in one direction only: a request may be looked up that never
//! went out. It is then settled as rejected, and the strategy knows that it did
//! not happen.

mod approved;
mod ending;
pub(crate) use ending::Ending;
pub use ending::{EndCheck, EndReceipt, RemainingOrder};

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::sync::Arc;

use keeper_events::{
    Decimal, EventPayload, Intent, IntentKey, IntentOutcome, IntentResult, MarketInfo, OrderStatus,
    OrderUpdate, Position, RejectedBy, Rejection, Start, StartCause, StopCause, Timestamp,
};
use keeper_hyperliquid::Cloid;
use serde::{Deserialize, Serialize};

use crate::bounds;
use crate::cloid::Tag;
use crate::deployment::{Deployment, Error, Step};
use crate::envelope::Envelope;
use crate::gate::{self, Standing, code};
use crate::host::Strategy;
use crate::ledger::{Ledger, PauseReason, StopId, Write};
use crate::store::{CommandId, Mandate, Outcome, Progress, Status, Store, WriteRecord, WriteState};
pub use approved::{Approved, CLOCK_TOLERANCE_MS, Circumstances, Loosening, Obstacle};

/// How often a strategy may answer the refusal of an intent with another intent
/// before the engine takes it for an endless loop.
const MAX_ROUNDS: u32 = 16;

/// How far the log of a deployment may be ahead of the clock before nothing is
/// opened any more.
///
/// The time in a log never goes backwards. If the clock of the machine was ahead
/// and has been set right, the log stays at the wrong time until the clock gets
/// there. Until then the strategy takes every price for an old one and no timer
/// goes off.
pub const MAX_CLOCK_LEAD_MS: u64 = 5_000;

/// Who wants something that can lead to a trade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    /// Somebody on this machine. Trusted only until a phone is paired: any program
    /// of the same user can run the command line.
    CommandLine,
    /// A phone that is paired, with its signature. Checking that is for the caller.
    Phone,
}

/// Who wants it, and the command it comes from, if there is one.
#[derive(Clone, Copy)]
pub(crate) struct By<'a> {
    pub origin: Origin,
    pub command: Option<Mandate<'a>>,
}

impl From<Origin> for By<'_> {
    fn from(origin: Origin) -> Self {
        Self {
            origin,
            command: None,
        }
    }
}

/// Something that only makes the risk smaller. Whoever may give a command at all may
/// give these.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Tightening {
    /// The id of the deployment. If there is none yet, there never will be.
    Pause(String),
    /// End the deployment, keeping its positions.
    End(String),
    EngageKillSwitch,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    /// The same command may arrive more than once, and is carried out once.
    pub id: CommandId,
    pub what: Tightening,
}

/// Anything that people can tell the engine to do.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Instruction {
    /// For [`Engine::obey`].
    Tighten(Command),
    /// For [`Engine::loosen`].
    Loosen(Box<Approved>),
}

impl From<Command> for Instruction {
    fn from(command: Command) -> Self {
        Self::Tighten(command)
    }
}

impl From<Approved> for Instruction {
    fn from(command: Approved) -> Self {
        Self::Loosen(Box::new(command))
    }
}

/// What became of an [`Instruction`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The latest receipt for a new or repeated request to end.
    End { receipt: EndReceipt, repeated: bool },
    /// It is in force.
    Accepted(Durability),
    /// It changed nothing.
    Refused(Refusal),
    /// It changed nothing, because the account cannot trade. This is a stable name for
    /// what is missing. Remembered as [`Refusal::NotReady`].
    NotReady(&'static str),
    /// There was one with this id before, and this is how that ended. Nothing was
    /// done now.
    Repeated(Result<(), Refusal>),
}

/// Why the engine does not do what it was asked to. The names are those of
/// `CommandRejectionReason` in `protocol/proto/sigla/keeper/command/v1`, except for
/// what no device can be told.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Refusal {
    /// A phone is paired, so the command line may only tighten.
    CommandLineNotTrusted,
    /// The device that sent the command is not pinned any more.
    PhoneNotPinned,
    /// The command came too late, or it is from the future.
    Expired,
    /// The kill switch was engaged or the deployment was paused, and whoever gave the
    /// command did not know. That includes a pause before the start.
    Superseded,
    KillSwitchEngaged,
    DeploymentExists,
    UnknownDeployment,
    /// A value in the envelope is not allowed.
    InvalidEnvelope,
    /// The envelope is for another version of the strategy.
    StrategyMismatch,
    /// The envelope is for other parameters or other markets.
    ParamsMismatch,
    /// The envelope is not that of the deployment.
    EnvelopeMismatch,
    /// Another deployment has one of the markets, or there is something in it that
    /// Keeper did not make.
    MarketInUse,
    /// The account cannot trade.
    NotReady,
    /// There is nothing to resume or to release.
    WrongState,
    DrawdownLimit,
    /// The positions are not those of the ledger.
    PositionMismatch,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::CommandLineNotTrusted => {
                "a phone was paired with this Keeper, so the command line can only stop things; \
                 use the phone"
            }
            Self::PhoneNotPinned => "the phone was removed",
            Self::Expired => "the command is too old, or a clock is wrong",
            Self::Superseded => {
                "the deployment was paused before it was started, or something was stopped \
                 after the command was signed"
            }
            Self::KillSwitchEngaged => "the kill switch is engaged",
            Self::DeploymentExists => "the deployment exists already",
            Self::UnknownDeployment => "there is no such deployment",
            Self::InvalidEnvelope => "the envelope has a value that is not allowed",
            Self::StrategyMismatch => "the envelope is for another version of the strategy",
            Self::ParamsMismatch => "the envelope is for other parameters",
            Self::EnvelopeMismatch => "the envelope is not that of the deployment",
            Self::MarketInUse => "something else is going on in one of the markets",
            Self::NotReady => "the account cannot trade yet",
            Self::WrongState => "there is nothing to resume or release",
            Self::DrawdownLimit => "the deployment reached its drawdown limit",
            Self::PositionMismatch => "the positions are not those of the ledger",
        })
    }
}

impl std::error::Error for Refusal {}

/// `KillSwitchStatus` of `protocol/proto/sigla/keeper/status/v1`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KillSwitch {
    pub engaged: bool,
    /// Names the latest engagement, also after its release.
    pub engagement: StopId,
    pub changed_at: Timestamp,
}

/// Whether something that is in force will still be after a restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub enum Durability {
    Stored,
    /// The store does not work.
    InMemoryOnly,
}

/// A write to send to Hyperliquid, or to look up there.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
    /// Names the write. For [`Write::Place`], this is the client order id.
    pub id: Cloid,
    /// The attached stop's client order id, in the same action.
    pub attached_cloid: Option<Cloid>,
    pub write: Write,
    /// When it was handed out to be sent.
    pub submitted_at: Timestamp,
    /// To be signed along with it. No other request has it, and it is close to
    /// `submitted_at`. Hyperliquid carries out at most one action per nonce, which
    /// is also how to find out for sure that a request will not arrive any more.
    pub nonce: u64,
}

/// How many writes of a deployment were sent and have no outcome yet.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OpenWrites {
    /// The answer may still come.
    pub in_flight: u32,
    /// The answer was lost, so they are being looked up.
    pub unresolved: u32,
}

/// How a write ended, as far as Hyperliquid or a look at it can tell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Answer {
    Accepted,
    /// Hyperliquid refused it.
    Rejected {
        /// Stable and machine-readable.
        code: String,
        /// For people.
        message: String,
    },
    /// The adapter refused it before sending it.
    NotSent {
        code: String,
        message: String,
    },
    /// It was not carried out and never will be. For a write that may still be on
    /// its way, this is `Unknown`.
    NeverArrived,
    /// Nobody knows yet. The write stays in [`Engine::unresolved`].
    Unknown,
}

/// One deployment with everything it needs to trade.
struct Account {
    deployment: Deployment,
    envelope: Envelope,
    tag: Tag,
    ledger: Ledger,
    /// A second, independent read is needed to close a changed position.
    /// This evidence expires on restart.
    close_read: Option<(EndCheck, BTreeMap<String, Decimal>)>,
    /// A fresh comparison is required after every process restart.
    recovering: bool,
    /// After the initial protection check, a cancellation can expose a new
    /// partial entry. Send its protection while fresh comparison is pending.
    protection_checked: bool,
    /// Steps that were not returned yet.
    done: Vec<Step>,
    /// There was an error, so the store may have more than `ledger`.
    stale: bool,
}

/// All deployments, the kill switch and the ledger. There must be only one per
/// store.
///
/// After an error, call [`Engine::poll`] until it succeeds. It goes on from what is
/// in the store. What was being told has to be told again, see [`Engine::handle`].
pub struct Engine {
    store: Store,
    kill_switch: Option<KillSwitch>,
    /// See [`Engine::halt`].
    is_halted: bool,
    accounts: BTreeMap<String, Account>,
    /// Requests that were handed out and not answered yet.
    in_flight: BTreeSet<Cloid>,
    is_clock_trusted: bool,
    simulated: bool,
    /// Deployments that must never start, as far as that could not be stored.
    barred: BTreeSet<String>,
    installed: Vec<Arc<Strategy>>,
}

impl Engine {
    /// Continues where the store ends. Deployments have to be
    /// [loaded](Self::load) one by one, because each needs its strategy.
    pub fn open(store: Store) -> Result<Self, Error> {
        Ok(Self {
            kill_switch: store.kill_switch()?,
            store,
            is_halted: false,
            accounts: BTreeMap::new(),
            in_flight: BTreeSet::new(),
            is_clock_trusted: true,
            simulated: false,
            barred: BTreeSet::new(),
            installed: Vec::new(),
        })
    }

    pub(crate) const fn simulate(&mut self) {
        self.simulated = true;
    }

    /// Offers a strategy to phones: they can see it, and start it by its hashes. It is
    /// for the caller to make sure that it really is by the publisher it names.
    pub fn install(&mut self, strategy: Arc<Strategy>) {
        self.installed.push(strategy);
    }

    /// The strategies that phones can start.
    #[must_use]
    pub fn installed(&self) -> &[Arc<Strategy>] {
        &self.installed
    }

    /// Says whether the time the engine is told can be relied on. Until it can,
    /// writes that open something are refused right before they would be sent.
    /// Everything else goes on.
    pub const fn trust_clock(&mut self, is_trusted: bool) {
        self.is_clock_trusted = is_trusted;
    }

    /// Notes that everything Hyperliquid reported about the account up to `time`
    /// was told. After a restart, [`Store::heard_until`] says where to go on.
    pub fn set_heard_until(&mut self, now: Timestamp, time: Timestamp) -> Result<(), Error> {
        Ok(self.store.set_heard_until(now, time)?)
    }

    /// See [`Store::agent_valid_until`].
    pub fn agent_valid_until(&self) -> Result<Option<Timestamp>, Error> {
        Ok(self.store.agent_valid_until()?)
    }

    pub fn set_agent_valid_until(&mut self, now: Timestamp, time: Timestamp) -> Result<(), Error> {
        Ok(self.store.set_agent_valid_until(now, time)?)
    }

    /// Deployments that were started and are not loaded yet.
    pub fn not_loaded(&self) -> Result<Vec<(String, Envelope)>, Error> {
        let mut found = Vec::new();
        for id in self.store.ledgers()? {
            if !self.accounts.contains_key(&id)
                && let Some((_, envelope, _)) = self.store.ledger(&id)?
            {
                found.push((id, envelope));
            }
        }
        Ok(found)
    }

    /// Continues a deployment after a restart. Call [`Engine::poll`] afterwards.
    /// For a strategy with recovery enabled, replay reports and look up unknown
    /// writes before [reconciling](Self::reconcile) the account and the book.
    pub fn load(&mut self, id: &str, strategy: Arc<Strategy>) -> Result<(), Error> {
        if self.accounts.contains_key(id) {
            // What is in memory may be ahead of the store.
            return Err(Refusal::DeploymentExists.into());
        }
        let (tag, envelope, ledger) = self.store.ledger(id)?.ok_or(Refusal::UnknownDeployment)?;
        let deployment = Deployment::open(&self.store, id, strategy.clone())?;
        envelope.check(&strategy, deployment.params())?;
        self.accounts.insert(
            id.to_owned(),
            Account {
                protection_checked: false,
                recovering: strategy.manifest().recovery && deployment.status() != Status::Ended,
                deployment,
                envelope,
                tag,
                ledger,
                close_read: None,
                done: Vec::new(),
                stale: false,
            },
        );
        // The kill switch may have been engaged without this deployment, or the program
        // ended before the pause was stored.
        self.pause_for_kill_switch(id);
        Ok(())
    }

    /// Starts a new deployment inside an envelope.
    ///
    /// `params` has to be complete. `markets` and `positions` are what Hyperliquid
    /// reports now; that nothing else is going on in these markets is for the
    /// caller to check.
    ///
    /// `by` decides whether it may be started at all.
    #[expect(
        clippy::too_many_arguments,
        reason = "all of it makes up the deployment"
    )]
    pub fn start(
        &mut self,
        by: Origin,
        id: &str,
        now: Timestamp,
        strategy: Arc<Strategy>,
        envelope: Envelope,
        params: &str,
        markets: Vec<MarketInfo>,
        positions: Vec<Position>,
    ) -> Result<Vec<Step>, Error> {
        let by = By::from(by);
        self.start_by(by, id, now, strategy, envelope, params, markets, positions)
    }

    #[expect(clippy::too_many_arguments, reason = "the same as in `start`")]
    fn start_by(
        &mut self,
        by: By,
        id: &str,
        now: Timestamp,
        strategy: Arc<Strategy>,
        envelope: Envelope,
        params: &str,
        markets: Vec<MarketInfo>,
        positions: Vec<Position>,
    ) -> Result<Vec<Step>, Error> {
        if self.is_stopped() {
            return Err(Refusal::KillSwitchEngaged.into());
        }
        // Both are looked at once more when the deployment is written.
        if by.origin == Origin::CommandLine && self.store.paired_at()?.is_some() {
            return Err(Refusal::CommandLineNotTrusted.into());
        }
        self.check_free(id)?;
        bounds::check_positions(&positions).map_err(Error::ImplausibleNumber)?;
        envelope.check(&strategy, params)?;
        self.check_markets_free(&envelope)?;

        let mut ledger = Ledger::new(envelope.allocated_usdc);
        ledger.engagement = self.kill_switch.map(|state| state.engagement);
        let start = Start {
            cause: StartCause::Deployed,
            markets,
            positions,
        };
        let (deployment, tag) = Deployment::start(
            &mut self.store,
            (by, id),
            strategy,
            params,
            now,
            start,
            (&envelope, &ledger),
        )?;
        self.accounts.insert(
            id.to_owned(),
            Account {
                deployment,
                envelope,
                tag,
                ledger,
                close_read: None,
                recovering: false,
                protection_checked: false,
                done: Vec::new(),
                stale: false,
            },
        );
        self.work(id, now, |store, deployment| {
            deployment.poll(store, now).map(drop)
        })
    }

    /// Whether a deployment with this id can be started.
    fn check_free(&self, id: &str) -> Result<(), Error> {
        if self.barred.contains(id) || self.store.is_barred(id)? {
            return Err(Refusal::Superseded.into());
        }
        if self.store.ledgers()?.iter().any(|other| other == id) {
            return Err(Refusal::DeploymentExists.into());
        }
        Ok(())
    }

    /// Whether no other deployment trades in these markets.
    fn check_markets_free(&self, envelope: &Envelope) -> Result<(), Error> {
        for other in self.store.ledgers()? {
            let taken = self.store.ledger(&other)?;
            if taken.is_some_and(|(_, taken, _)| {
                taken
                    .markets
                    .iter()
                    .any(|market| envelope.markets.contains(market))
            }) && self.status(&other)? != Some(Status::Ended)
            {
                return Err(Refusal::MarketInUse.into());
            }
        }
        Ok(())
    }

    // ---- What happens ----

    /// Tells a deployment what happened: market data, funding, and what became of
    /// its orders. Starts, stops, timers and answers have their own functions.
    ///
    /// Everything that comes from Hyperliquid may be told again, and has to be
    /// after an error: it may not have got into the log.
    ///
    /// Numbers too large to calculate with never get into the log. In a price,
    /// they are an error, and telling it again is no use. In a report about the
    /// deployment's own orders or money, they pause it.
    pub fn handle(
        &mut self,
        id: &str,
        now: Timestamp,
        payload: EventPayload,
    ) -> Result<Vec<Step>, Error> {
        if let Err(what) = bounds::check(&payload) {
            let error = Error::ImplausibleNumber(what);
            return match payload {
                // It concerns the position or the money, and is not in the ledger.
                EventPayload::Fill(_) | EventPayload::OrderUpdate(_) | EventPayload::Funding(_) => {
                    let reason = PauseReason::PositionMismatch;
                    let _ = self.pause(id, now, reason, &error.to_string())?;
                    self.work(id, now, |_, _| Ok(()))
                }
                _ => Err(error),
            };
        }
        match &payload {
            EventPayload::Reconciled { .. }
            | EventPayload::Start(_)
            | EventPayload::Stop(_)
            | EventPayload::IntentResult(_)
            | EventPayload::TimerFired(_)
            | EventPayload::TimerMissed(_) => {
                return Err(Error::Unexpected(
                    "the engine makes these events itself".into(),
                ));
            }
            EventPayload::OrderUpdate(update) => {
                if !self.settle_by_evidence(id, now, &update.order, update.time, Some(update))? {
                    return self.work(id, now, |_, _| Ok(()));
                }
                let account = self.account(id)?;
                if account.deployment.manifest().wait_for_ioc_fills && update.status.is_final() {
                    if account.ledger.has_deferred_terminal(&update.order) {
                        return self.work(id, now, |_, _| Ok(()));
                    }
                    let opening_ioc = update.status == OrderStatus::Filled
                        && account.ledger.is_opening_ioc(&update.order);
                    // A replacement entry cannot rely on a cancellation until
                    // the parent has no missing fills or unconfirmed remainder.
                    let canceled_entry = account.deployment.manifest().recovery
                        && update.status == OrderStatus::Canceled
                        && account.ledger.awaiting_entry_cancellation(update);
                    if opening_ioc || canceled_entry {
                        let mut ledger = account.ledger.clone();
                        ledger.defer_terminal(update);
                        self.advance(id, now, ledger, &Progress::default())?;
                        return self.work(id, now, |_, _| Ok(()));
                    }
                }
            }
            EventPayload::Fill(fill) => {
                if !self.settle_by_evidence(id, now, &fill.order, fill.time, None)? {
                    return self.work(id, now, |_, _| Ok(()));
                }
            }
            EventPayload::CandleClosed(candle) => {
                // While it runs, the log has the price.
                if self.account(id)?.deployment.status() == Status::Paused {
                    self.follow_price(id, now, &candle.market, candle.close, candle.close_time)?;
                }
            }
            EventPayload::Quote(quote) => {
                if self.account(id)?.deployment.status() == Status::Paused {
                    self.follow_price(id, now, &quote.market, quote.mark_price, now)?;
                }
            }
            EventPayload::Funding(_) => {}
            EventPayload::Liquidation(_) => {
                return Err(Error::Unexpected(
                    "liquidations come from the simulated exchange".into(),
                ));
            }
        }
        self.work(id, now, |store, deployment| {
            deployment.handle(store, now, payload).map(drop)
        })
    }

    pub(crate) fn liquidate(
        &mut self,
        id: &str,
        now: Timestamp,
        exit: keeper_events::Liquidation,
    ) -> Result<Vec<Step>, Error> {
        self.work(id, now, |store, deployment| {
            deployment.liquidate(store, now, exit).map(drop)
        })
    }

    /// Tells the price of a market at `time`, for the drawdown limit. Strategies do
    /// not hear of it.
    ///
    /// The engine also takes prices from the market data of the strategies. That is
    /// not enough: a strategy may ask for none, or for one candle a day. So call
    /// this for every market of [`Ledger::markets`], often.
    pub fn mark_price(
        &mut self,
        now: Timestamp,
        market: &str,
        price: Decimal,
        time: Timestamp,
    ) -> Result<(), Error> {
        bounds::check_number("price", price).map_err(Error::ImplausibleNumber)?;
        let ids: Vec<_> = self
            .accounts
            .iter()
            .filter(|(_, account)| account.ledger.markets.contains_key(market))
            .map(|(id, _)| id.clone())
            .collect();
        for id in ids {
            self.follow_price(&id, now, market, price, time)?;
            self.absorb(&id, now)?;
        }
        Ok(())
    }

    /// Deals with everything that is due at `now`, in every deployment. Call it
    /// every few seconds even if no timer is due: some things are tried again
    /// after a while.
    ///
    /// An error in one deployment does not keep the others from their turn. The
    /// first one is returned, and all steps come with the next call that succeeds.
    pub fn poll(&mut self, now: Timestamp) -> Result<Vec<(String, Vec<Step>)>, Error> {
        let ids: Vec<_> = self.accounts.keys().cloned().collect();
        let mut result = Ok(());
        for id in ids {
            result = result.and(self.run_deployment(&id, now, |store, deployment| {
                deployment.poll(store, now).map(drop)
            }));
        }
        result?;
        Ok(self
            .accounts
            .iter_mut()
            .filter(|(_, account)| !account.done.is_empty())
            .map(|(id, account)| (id.clone(), std::mem::take(&mut account.done)))
            .collect())
    }

    /// When [`Engine::poll`] has something to do next.
    #[must_use]
    pub fn next_timer(&self) -> Option<Timestamp> {
        self.accounts
            .values()
            .filter_map(|account| account.deployment.next_timer())
            .min()
    }

    // ---- What goes out ----

    /// The next write to send. Those that reduce risk come first.
    ///
    /// By the time this returns, it is on disk that the write is being sent. Send
    /// it once, whatever happens, and call [`Engine::answered`].
    pub fn next_request(&mut self, now: Timestamp) -> Result<Option<Request>, Error> {
        self.next_of(now, |_| true)
    }

    /// Like [`Engine::next_request`], but only for writes that reduce risk. For as
    /// long as something is missing that the others need. They wait.
    pub fn next_safe_request(&mut self, now: Timestamp) -> Result<Option<Request>, Error> {
        self.next_of(now, Write::reduces_risk)
    }

    fn next_of(
        &mut self,
        now: Timestamp,
        is_wanted: impl Fn(&Write) -> bool,
    ) -> Result<Option<Request>, Error> {
        let is_clock_trusted = self.is_clock_trusted;
        'again: loop {
            let mut pending: Vec<_> = self
                .store
                .open_writes()?
                .into_iter()
                .filter(|(id, record)| {
                    record.state == WriteState::Pending && self.accounts.contains_key(id)
                })
                .filter_map(|(id, record)| Some((id, record.write.clone()?, record)))
                .filter(|(_, write, _)| is_wanted(write))
                .collect();
            pending.sort_by_key(|(_, write, _)| !write.reduces_risk());

            for (id, mut write, mut record) in pending {
                self.refresh(&id)?;
                let kill_switch = self.is_stopped();
                let account = &self.accounts[&id];
                let tag = account.tag;
                let mut ledger = account.ledger.clone();
                if let Some(end) = &ledger.ending
                    && record
                        .key
                        .as_ref()
                        .is_some_and(|key| !end.own.contains(key))
                {
                    let rejection = gate::refuse(code::PAUSED, "the deployment is ending");
                    self.settle(&id, now, record, Some(rejection))?;
                    self.absorb(&id, now)?;
                    continue 'again;
                }
                if account.recovering
                    && ledger.ending.is_none()
                    && !matches!(write, Write::Cancel { .. })
                    && (!account.protection_checked || !write.reduces_risk())
                {
                    continue;
                }
                let is_time_right =
                    is_clock_trusted && account.deployment.last_time() <= now + MAX_CLOCK_LEAD_MS;
                // A recovery cancellation of a local order must never send
                // the very order it is trying to withdraw.
                if account.recovering
                    && let Write::Cancel { order, .. } = &write
                    && let Some((owner, pending)) = self.store.write(*order)?
                    && owner == id
                    && pending.state == WriteState::Pending
                {
                    let rejection = gate::refuse("withdrawn", "canceled locally before submission");
                    self.settle(&id, now, pending, Some(rejection))?;
                    self.absorb(&id, now)?;
                    continue 'again;
                }
                ledger.update_write(&mut write);
                match gate::recheck(&account.envelope, kill_switch, &ledger, &write) {
                    None => {}
                    Some(Ok(())) if !is_time_right && !write.reduces_risk() => {
                        let message = "the clock of this machine is or was wrong";
                        let rejection = gate::refuse(code::CLOCK_NOT_TRUSTED, message);
                        self.settle(&id, now, record, Some(rejection))?;
                        self.absorb(&id, now)?;
                        continue 'again;
                    }
                    Some(Err(rejection)) => {
                        self.settle(&id, now, record, Some(rejection))?;
                        self.absorb(&id, now)?;
                        continue 'again;
                    }
                    Some(Ok(())) => {
                        record.state = WriteState::Submitted;
                        record.submitted_at = Some(now);
                        // Never one that was used, even if the clock went back.
                        let last = self.store.last_nonce()?;
                        let nonce = last.map_or(now, |last| now.max(last + 1));
                        record.nonce = Some(nonce);
                        record.write = Some(write.clone());
                        ledger.mark_sent(&write);
                        let request = Request {
                            id: record.cloid,
                            attached_cloid: attached_cloid(tag, &id, &write),
                            write,
                            submitted_at: now,
                            nonce,
                        };
                        let step = Progress {
                            moved: Some(record),
                            sync: true,
                            ..Progress::default()
                        };
                        self.advance(&id, now, ledger, &step)?;
                        self.in_flight.insert(request.id);
                        return Ok(Some(request));
                    }
                }
            }
            return Ok(None);
        }
    }

    /// Writes that were sent, or may have been, and whose outcome is not known.
    /// Look each of them up by its id; never send it again.
    ///
    /// After a restart these are all that were not answered before.
    pub fn unresolved(&self) -> Result<Vec<Request>, Error> {
        Ok(self
            .store
            .open_writes()?
            .into_iter()
            .filter(|(id, record)| {
                record.state != WriteState::Pending
                    && !self.in_flight.contains(&record.cloid)
                    && self.accounts.contains_key(id)
            })
            .filter_map(|(id, record)| {
                let write = record.write?;
                Some(Request {
                    id: record.cloid,
                    attached_cloid: attached_cloid(self.tag(&id)?, &id, &write),
                    write,
                    submitted_at: record.submitted_at?,
                    nonce: record.nonce?,
                })
            })
            .collect())
    }

    /// How many writes of a deployment wait for their outcome.
    pub fn open_writes(&self, id: &str) -> Result<OpenWrites, Error> {
        let mut open = OpenWrites::default();
        for (owner, record) in self.store.open_writes()? {
            if owner != id || record.state == WriteState::Pending {
                continue;
            }
            if self.in_flight.contains(&record.cloid) {
                open.in_flight += 1;
            } else {
                open.unresolved += 1;
            }
        }
        Ok(open)
    }

    /// Tells how a request ended. An answer that comes after the outcome is known
    /// changes nothing.
    pub fn answered(
        &mut self,
        now: Timestamp,
        request: Cloid,
        answer: Answer,
    ) -> Result<Vec<Step>, Error> {
        // First of all: if storing fails, it has to be looked up.
        self.in_flight.remove(&request);
        let (id, mut record) = self
            .store
            .write(request)?
            .ok_or_else(|| Error::Unexpected(format!("{request} is no write of this ledger")))?;
        if record.state == WriteState::Settled {
            return Ok(Vec::new());
        }
        if record.state == WriteState::Pending {
            return Err(Error::Unexpected(format!("{request} was never sent")));
        }
        let rejection = match answer {
            Answer::Accepted => None,
            Answer::Rejected { code, message } => Some(Rejection {
                by: RejectedBy::Venue,
                code,
                message,
            }),
            Answer::NotSent { code, message } => Some(gate::refuse(&code, message)),
            Answer::NeverArrived => Some(gate::refuse(
                code::NEVER_ARRIVED,
                "the request did not reach Hyperliquid",
            )),
            Answer::Unknown => {
                if record.state != WriteState::Unresolved {
                    record.state = WriteState::Unresolved;
                    self.refresh(&id)?;
                    let ledger = self.account(&id)?.ledger.clone();
                    let step = Progress {
                        moved: Some(record),
                        ..Progress::default()
                    };
                    self.advance(&id, now, ledger, &step)?;
                }
                return Ok(Vec::new());
            }
        };
        self.refresh(&id)?;
        self.settle(&id, now, record, rejection)?;
        self.work(&id, now, |_, _| Ok(()))
    }

    /// The deployment and the key an order belongs to. `None` if Keeper did not
    /// place it. Whether the first bytes look like Keeper's does not matter.
    pub fn owner(&self, order: Cloid) -> Result<Option<(String, IntentKey)>, Error> {
        if let Some(owner) = self.store.attached_owner(order)? {
            return Ok(Some(owner));
        }
        Ok(self.store.write(order)?.and_then(|(id, record)| {
            // A write that was refused has no order, but the same key.
            matches!(record.write, Some(Write::Place(_))).then_some((id, record.key?))
        }))
    }

    /// The same ownership by venue id, even after the order has left the book.
    #[must_use]
    pub fn owner_by_id(&self, oid: u64) -> Option<(String, IntentKey)> {
        self.accounts.iter().find_map(|(id, account)| {
            account
                .ledger
                .order_ids
                .iter()
                .find(|(_, known)| **known == oid)
                .map(|(key, _)| (id.clone(), key.clone()))
        })
    }

    /// Bind the venue id before processing any reports that might refer to it alone.
    pub fn bind_order(&mut self, now: Timestamp, cloid: Cloid, oid: u64) -> Result<(), Error> {
        let Some((id, key)) = self.owner(cloid)? else {
            return Ok(());
        };
        self.refresh(&id)?;
        let known = self.account(&id)?.ledger.order_id(&key);
        if known == Some(oid) {
            return Ok(());
        }
        if known.is_some() || self.owner_by_id(oid).is_some() {
            return Err(Error::Unexpected(format!(
                "conflicting order ids for {key} and {oid}"
            )));
        }
        let mut ledger = self.account(&id)?.ledger.clone();
        ledger.order_ids.insert(key, oid);
        self.advance(&id, now, ledger, &Progress::default())
    }

    /// A waitingForTrigger reply means the stop is active even if the fill
    /// report is still on its way. Only the fill itself changes the position.
    pub fn activate_stop(&mut self, now: Timestamp, child: Cloid) -> Result<(), Error> {
        let Some((id, key)) = self.store.attached_owner(child)? else {
            return Ok(());
        };
        self.refresh(&id)?;
        let mut ledger = self.account(&id)?.ledger.clone();
        if let Some(stop) = ledger.orders.get_mut(&key)
            && stop.waiting_for_parent()
        {
            stop.activate();
            self.advance(&id, now, ledger, &Progress::default())?;
        }
        Ok(())
    }

    /// Remember an open order's actual remainder. A late snapshot can never
    /// restore size, and an absent fill is still reserved until it arrives.
    pub fn observe_open(
        &mut self,
        now: Timestamp,
        oid: u64,
        remaining: Decimal,
    ) -> Result<(), Error> {
        let Some((id, key)) = self.owner_by_id(oid) else {
            return Ok(());
        };
        self.refresh(&id)?;
        let ledger = &self.account(&id)?.ledger;
        if !ledger
            .orders
            .get(&key)
            .is_some_and(|order| order.terms.size > remaining && !order.is_over())
        {
            return Ok(());
        }
        bounds::check_number("size", remaining).map_err(Error::ImplausibleNumber)?;
        let mut ledger = ledger.clone();
        ledger.orders.get_mut(&key).unwrap().observe_size(remaining);
        self.advance(&id, now, ledger, &Progress::default())
    }

    /// When an order was handed out. This bounds the history needed to check
    /// its fills, even after the deployment has been running for a long time.
    pub fn submitted_at(&self, id: &str, key: &IntentKey) -> Result<Option<Timestamp>, Error> {
        Ok(self
            .store
            .write_of_key(id, key)?
            .and_then(|record| record.submitted_at))
    }

    /// Release the untraded remainder of orders already recorded when
    /// a matching comparison began. A known gap still needs the actual fills.
    pub fn confirm_remainders(
        &mut self,
        id: &str,
        now: Timestamp,
        keys: &[IntentKey],
    ) -> Result<(), Error> {
        self.refresh(id)?;
        let mut ledger = self.account(id)?.ledger.clone();
        for key in keys {
            if let Some(order) = ledger.orders.get_mut(key)
                && order.awaiting_comparison
                && order.missing.is_zero()
            {
                order.awaiting_comparison = false;
                order.terms.size = Decimal::ZERO;
                if order.accounted_for() {
                    ledger.orders.remove(key);
                }
            }
        }
        self.advance(id, now, ledger, &Progress::default())?;
        if self.account(id)?.ledger.ready_terminal().is_some() {
            self.absorb(id, now)?;
        }
        Ok(())
    }

    /// The deployment a request belongs to.
    pub fn deployment_of(&self, request: Cloid) -> Result<Option<String>, Error> {
        Ok(self.store.write(request)?.map(|(id, _)| id))
    }

    // ---- Stopping and going on ----

    /// Carries out a command, unless that was done before.
    ///
    /// What it asks for is in force when this returns, even if it could not be
    /// stored. After an error, it is not.
    ///
    /// `now` must not be later than it is, or the log of a deployment gets stuck in
    /// the future. If nobody knows, see [`Engine::time_for`].
    pub fn obey(&mut self, now: Timestamp, command: &Command) -> Result<Verdict, Error> {
        let id = &command.id;
        // If that cannot be read, stopping twice does less harm than not at all.
        if let Ok(Some(earlier)) = self.store.command(id) {
            return Ok(match earlier {
                Ok(()) => self.verdict(id, true),
                Err(refusal) => Verdict::Repeated(Err(refusal)),
            });
        }
        let deployment = match &command.what {
            Tightening::EngageKillSwitch => {
                return Ok(Verdict::Accepted(self.engage(now, Some(id))));
            }
            Tightening::Pause(deployment) => deployment,
            Tightening::End(deployment) => {
                return match self.request_end(deployment, now, *id, None) {
                    Ok(()) => Ok(self.verdict(id, false)),
                    Err(Error::NotAllowed(refusal)) => {
                        self.store.refuse_command(now, id, refusal)?;
                        Ok(Verdict::Refused(refusal))
                    }
                    Err(error) => Err(error),
                };
            }
        };
        if !self.accounts.contains_key(deployment) {
            if matches!(self.store.ledger(deployment), Ok(Some(_))) {
                // It was started, and not loaded. Barring it would not stop it.
                return Err(Refusal::UnknownDeployment.into());
            }
            let stored = self.store.bar_deployment(now, deployment, id);
            if stored.is_err() {
                self.barred.insert(deployment.clone());
            }
            return Ok(Verdict::Accepted(durability(&stored)));
        }
        let reason = PauseReason::Requested;
        match self.pause_by(deployment, now, reason, "someone asked for it", Some(id)) {
            Ok(durability) => Ok(Verdict::Accepted(durability)),
            Err(Error::NotAllowed(refusal)) => {
                // If this is lost, a repeat is refused all the same.
                drop(self.store.refuse_command(now, id, refusal));
                Ok(Verdict::Refused(refusal))
            }
            Err(error) => Err(error),
        }
    }

    /// The time to carry out a command at when the clock of the machine, which says
    /// `wall`, may be wrong. A command cannot wait until somebody knows.
    #[must_use]
    pub fn time_for(&self, command: &Command, wall: Timestamp) -> Timestamp {
        match &command.what {
            // It gets into no log.
            Tightening::EngageKillSwitch => wall,
            Tightening::Pause(id) | Tightening::End(id) => self
                .deployment(id)
                .map_or(wall, |deployment| deployment.last_time()),
        }
    }

    /// Pauses a deployment: nothing opens a position any more, and the opening
    /// orders at Hyperliquid are cancelled by the next requests. Pausing a paused
    /// deployment counts as another pause.
    ///
    /// It is in force when this returns, even if it could not be stored.
    pub fn pause(
        &mut self,
        id: &str,
        now: Timestamp,
        reason: PauseReason,
        message: &str,
    ) -> Result<Durability, Error> {
        self.pause_by(id, now, reason, message, None)
    }

    fn pause_by(
        &mut self,
        id: &str,
        now: Timestamp,
        reason: PauseReason,
        message: &str,
        command: Option<&CommandId>,
    ) -> Result<Durability, Error> {
        // After an error, the deployment does not know for sure.
        let end = self.store.last(id).ok().flatten();
        let account = self
            .accounts
            .get_mut(id)
            .ok_or(Refusal::UnknownDeployment)?;
        if account.deployment.status() == Status::Ended {
            return Err(Refusal::WrongState.into());
        }
        let after = end.map_or_else(|| account.deployment.end_of_log(), |(seq, _)| seq);
        account
            .ledger
            .add_pause(after, now, reason, message.to_owned());

        let stored = self.refresh(id).and_then(|()| {
            let ledger = self.account(id)?.ledger.clone();
            let step = Progress {
                command: command.copied(),
                sync: true,
                ..Progress::default()
            };
            self.advance(id, now, ledger, &step)
        });
        if stored.is_ok() {
            // Tells the strategy and cancels the orders. If that fails, the next
            // poll does it, and reports the error if there still is one.
            drop(self.absorb(id, now));
        }
        Ok(durability(&stored))
    }

    /// Lets a paused deployment go on.
    ///
    /// `positions` are what Hyperliquid reports now. If they are not those of the
    /// ledger, `accept_changed_positions` says that the user knows.
    pub fn resume(
        &mut self,
        id: &str,
        now: Timestamp,
        markets: Vec<MarketInfo>,
        positions: Vec<Position>,
        accept_changed_positions: bool,
    ) -> Result<Vec<Step>, Error> {
        let circumstances = Circumstances {
            markets,
            positions,
            obstacle: None,
        };
        self.resume_by(None, id, now, circumstances, accept_changed_positions)
    }

    fn resume_by(
        &mut self,
        command: Option<Mandate>,
        id: &str,
        now: Timestamp,
        circumstances: Circumstances,
        accept_changed_positions: bool,
    ) -> Result<Vec<Step>, Error> {
        let Circumstances {
            markets,
            positions,
            obstacle,
        } = circumstances;
        bounds::check_positions(&positions).map_err(Error::ImplausibleNumber)?;
        self.refresh(id)?;
        // Whatever is left from before the resumption belongs to the pause.
        self.absorb(id, now)?;
        let kill_switch = self.is_stopped();
        let account = &self.accounts[id];
        if account.deployment.status() == Status::Ended || account.ledger.ending.is_some() {
            return Err(Refusal::WrongState.into());
        }
        Standing::of(&account.ledger, kill_switch).may_resume()?;
        let known_mismatch = account.ledger.pause().is_some_and(|pause| {
            pause
                .causes
                .iter()
                .any(|cause| cause.reason == PauseReason::PositionMismatch)
        });
        if known_mismatch && !account.deployment.manifest().resume_after_position_change {
            return Err(Refusal::PositionMismatch.into());
        }
        if !self.settled_for_resume(id)? {
            return Err(Refusal::WrongState.into());
        }
        let mismatch = known_mismatch
            || account.ledger.markets().iter().any(|(name, market)| {
                let reported: Decimal = positions
                    .iter()
                    .filter(|position| position.market == *name)
                    .map(|position| position.size)
                    .sum();
                market.holding.size != reported
            });
        if mismatch
            && (!accept_changed_positions
                || !account.deployment.manifest().resume_after_position_change)
        {
            if !known_mismatch && !account.deployment.manifest().resume_after_position_change {
                let _ = self.pause(id, now, PauseReason::PositionMismatch,
                    "The reported position differs from the ledger. This deployment can only end or close.")?;
            }
            return Err(Refusal::PositionMismatch.into());
        }
        if let Some(obstacle) = obstacle {
            return Err(obstacle.refusal().into());
        }

        // Once the start is in the log, nothing may be left that only memory knows of: a
        // restart would find the pause of the kill switch missing.
        let ledger = account.ledger.clone();
        self.advance(id, now, ledger, &Progress::default())?;
        let lost_timers = self.account(id)?.ledger.lost_timers.clone();
        let start = EventPayload::Start(Start {
            cause: StartCause::Resumed,
            markets,
            positions,
        });
        self.work(id, now, |store, deployment| {
            for timer in &lost_timers {
                deployment.restore_timer(store, timer)?;
            }
            deployment.resume(store, now, start, command).map(drop)
        })
    }

    /// From now on only writes that reduce risk go out, and the opening orders at
    /// Hyperliquid are cancelled by the next requests. Every deployment is paused, and
    /// stays so after the release. Engaging it again counts as another engagement.
    ///
    /// It is in force when this returns, even if it could not be stored.
    pub fn engage_kill_switch(&mut self, now: Timestamp) -> Durability {
        self.engage(now, None)
    }

    fn engage(&mut self, now: Timestamp, command: Option<&CommandId>) -> Durability {
        let state = KillSwitch {
            engaged: true,
            engagement: StopId::random(),
            changed_at: now,
        };
        self.kill_switch = Some(state);
        // Once this is stored, so is every pause that follows from it: whoever loads a
        // deployment finds out that it is missing.
        let result = durability(&self.store.set_kill_switch(&state, command));
        let ids: Vec<_> = self.accounts.keys().cloned().collect();
        for id in &ids {
            self.pause_for_kill_switch(id);
        }
        self.withdraw_all();
        result
    }

    /// Adds the pause that belongs to the latest engagement of the kill switch, if it is
    /// missing, whether or not the switch was released since. It is in force when this
    /// returns. If it cannot be stored, it is found missing again after a restart.
    fn pause_for_kill_switch(&mut self, id: &str) {
        let Some(state) = self.kill_switch else {
            return;
        };
        // After an error, the deployment does not know for sure.
        let end = self.store.last(id).ok().flatten();
        let Some(account) = self.accounts.get_mut(id) else {
            return;
        };
        if account.deployment.status() == Status::Ended
            || account.ledger.engagement == Some(state.engagement)
        {
            return;
        }
        let after = end.map_or_else(|| account.deployment.end_of_log(), |(seq, _)| seq);
        account.ledger.engagement = Some(state.engagement);
        account.ledger.add_pause(
            after,
            state.changed_at,
            PauseReason::KillSwitch,
            "the kill switch was engaged".to_owned(),
        );
        // Nobody may know what time it is, so this is that of the log.
        let time = account.deployment.last_time();
        drop(self.refresh(id).and_then(|()| {
            let ledger = self.account(id)?.ledger.clone();
            self.advance(id, time, ledger, &Progress::default())
        }));
    }

    /// Stops everything the way the kill switch does, for as long as this engine is
    /// there. Nothing is stored about it, and whether the kill switch is engaged stays
    /// as it is: that is for people to decide.
    pub fn halt(&mut self) {
        self.is_halted = true;
        self.withdraw_all();
    }

    /// Takes the kill switch back. That lets nothing trade: every deployment stays paused
    /// until it is resumed.
    pub fn release_kill_switch(&mut self, now: Timestamp) -> Result<(), Error> {
        self.release(None, now)
    }

    fn release(&mut self, command: Option<Mandate>, now: Timestamp) -> Result<(), Error> {
        let state = self
            .kill_switch
            .filter(|state| state.engaged)
            .ok_or(Refusal::WrongState)?;
        let state = KillSwitch {
            engaged: false,
            changed_at: now,
            ..state
        };
        self.store.release_kill_switch(&state, command)??;
        self.kill_switch = Some(state);
        Ok(())
    }

    // ---- Looking at it ----

    /// `None` if the kill switch was never engaged.
    #[must_use]
    pub const fn kill_switch(&self) -> Option<KillSwitch> {
        self.kill_switch
    }

    /// A strategy that reconciles its own legs must see all the terminal
    /// reports before a pause can end. A cancellation answer alone is not enough.
    pub fn settled_for_resume(&self, id: &str) -> Result<bool, Error> {
        let account = self.accounts.get(id).ok_or(Refusal::UnknownDeployment)?;
        if !account.deployment.manifest().recovery {
            return Ok(true);
        }
        Ok(!account.recovering
            && !account.ledger.orders.values().any(|order| {
                !order.terms.reduce_only
                    || !order.missing.is_zero()
                    || order.awaiting_comparison
                    || order.stage == crate::ledger::Stage::Triggered
            })
            && !self
                .store
                .open_writes()?
                .iter()
                .any(|(owner, _)| owner == id))
    }

    /// Reconnects have the same uncertainty as restarts. Bar new exposure
    /// until the driver has caught up with reports and compared the book.
    pub fn reconnect(&mut self) {
        for account in self.accounts.values_mut() {
            if account.deployment.manifest().recovery
                && account.deployment.status() != Status::Ended
            {
                account.recovering = true;
                account.protection_checked = false;
            }
        }
    }

    /// Whether this deployment needs a fresh comparison before sending strategy orders.
    #[must_use]
    pub fn recovering(&self, id: &str) -> bool {
        self.accounts
            .get(id)
            .is_some_and(|account| account.recovering && account.ledger.ending.is_none())
    }

    /// The driver supplies a complete, fresh read after replaying the venue's reports.
    /// Pending writes are local intentions. They cannot count as protection.
    pub fn reconcile(
        &mut self,
        id: &str,
        now: Timestamp,
        positions: &BTreeMap<String, Decimal>,
        orders: &BTreeMap<Cloid, Decimal>,
        marks: &BTreeMap<String, Decimal>,
    ) -> Result<Vec<Step>, Error> {
        self.refresh(id)?;
        if !self.recovering(id) {
            return Ok(Vec::new());
        }
        let account = &self.accounts[id];
        let ledger = &account.ledger;
        if ledger.cursor != account.deployment.end_of_log()
            || self.open_writes(id)? != OpenWrites::default()
            || ledger.orders.values().any(|order| {
                order.recovery_cancel
                    || !order.missing.is_zero()
                    || order.awaiting_comparison
                    || order.stage == crate::ledger::Stage::Triggered
                    || order.is_placed()
                        && (!order.is_over() && orders.get(&order.cloid) != Some(&order.terms.size))
            })
            || ledger.markets.iter().any(|(name, market)| {
                positions.get(name).copied().unwrap_or_default() != market.holding.size
            })
            || ledger.pause().is_some_and(|pause| {
                pause
                    .causes
                    .iter()
                    .any(|cause| cause.reason == PauseReason::PositionMismatch)
            })
        {
            return Ok(Vec::new());
        }
        for cloid in orders.keys() {
            if !ledger.sent_orders().any(|order| order.cloid == *cloid)
                && self.owner(*cloid)?.is_some_and(|(owner, _)| owner == id)
            {
                return Ok(Vec::new());
            }
        }
        let mut markets = Vec::new();
        for (name, market) in &ledger.markets {
            let (Some(&mark), Some(class), Some(size_decimals)) =
                (marks.get(name), market.class, market.size_decimals)
            else {
                return Ok(Vec::new());
            };
            if mark <= Decimal::ZERO {
                return Ok(Vec::new());
            }
            bounds::check_number("mark price", mark).map_err(Error::ImplausibleNumber)?;
            markets.push(MarketInfo {
                market: name.clone(),
                class,
                size_decimals,
                max_leverage: market.max_leverage,
                mark_price: Some(mark),
            });
        }
        if markets.is_empty() {
            return Ok(Vec::new());
        }
        let armed = ledger
            .open_orders()
            .filter(|order| order.armed())
            .map(|order| order.terms.key.clone())
            .collect();
        let payload = EventPayload::Reconciled { markets, armed };
        let steps = self.work(id, now, |store, deployment| {
            deployment.reconciled(store, now, payload).map(drop)
        })?;
        // A cancellation can race a fill. Only a new comparison, including
        // the new mark, can authorize the next round of opening writes.
        let account = self.account(id)?;
        account.recovering = account.ledger.orders.values().any(|o| o.recovery_cancel);
        account.protection_checked = account.recovering;
        Ok(steps)
    }

    /// Whether a deployment that is loaded can open anything now.
    #[must_use]
    pub fn may_open(&self, id: &str) -> bool {
        let kill_switch = self.is_stopped();
        self.accounts.get(id).is_some_and(|account| {
            let standing = Standing::of(&account.ledger, kill_switch);
            !account.recovering
                && account.deployment.status() == Status::Running
                && standing.may_open().is_ok()
        })
    }

    #[must_use]
    pub fn is_kill_switch_engaged(&self) -> bool {
        self.kill_switch.is_some_and(|state| state.engaged)
    }

    /// The ids of all deployments that are loaded.
    pub fn deployments(&self) -> impl Iterator<Item = &str> {
        self.accounts.keys().map(String::as_str)
    }

    /// Only for deployments that are loaded, like the next three.
    #[must_use]
    pub fn ledger(&self, id: &str) -> Option<&Ledger> {
        Some(&self.accounts.get(id)?.ledger)
    }

    #[must_use]
    pub fn envelope(&self, id: &str) -> Option<&Envelope> {
        Some(&self.accounts.get(id)?.envelope)
    }

    /// The part that all client order ids of the deployment begin with.
    #[must_use]
    pub fn tag(&self, id: &str) -> Option<Tag> {
        Some(self.accounts.get(id)?.tag)
    }

    #[must_use]
    pub fn deployment(&self, id: &str) -> Option<&Deployment> {
        Some(&self.accounts.get(id)?.deployment)
    }

    #[must_use]
    pub const fn store(&self) -> &Store {
        &self.store
    }

    /// Tests only.
    #[cfg(test)]
    pub(crate) const fn store_for_tests(&mut self) -> &mut Store {
        &mut self.store
    }

    #[cfg(test)]
    pub(crate) fn into_store(self) -> Store {
        self.store
    }

    // ---- Inside ----

    fn status(&self, id: &str) -> Result<Option<Status>, Error> {
        Ok(self.store.record(id)?.map(|record| record.status))
    }

    fn account(&mut self, id: &str) -> Result<&mut Account, Error> {
        Ok(self
            .accounts
            .get_mut(id)
            .ok_or(Refusal::UnknownDeployment)?)
    }

    /// Reads the ledger again after an error.
    fn refresh(&mut self, id: &str) -> Result<(), Error> {
        let account = self
            .accounts
            .get_mut(id)
            .ok_or(Refusal::UnknownDeployment)?;
        if account.stale {
            let (_, _, mut stored) = self.store.ledger(id)?.ok_or(Refusal::UnknownDeployment)?;
            stored.keep_pause_of(&account.ledger);
            account.ledger = stored;
            account.stale = false;
        }
        Ok(())
    }

    /// Stores a new version of a ledger and only then uses it.
    fn advance(
        &mut self,
        id: &str,
        now: Timestamp,
        ledger: Ledger,
        step: &Progress,
    ) -> Result<(), Error> {
        let account = self
            .accounts
            .get_mut(id)
            .ok_or(Refusal::UnknownDeployment)?;
        account.stale = true;
        self.store.advance(id, now, &ledger, step)?;
        account.ledger = ledger;
        account.stale = false;
        Ok(())
    }

    /// Lets the deployment do something, and then does everything that follows
    /// from it. Returns every step that was not returned yet.
    fn work(
        &mut self,
        id: &str,
        now: Timestamp,
        feed: impl FnOnce(&mut Store, &mut Deployment) -> Result<(), Error>,
    ) -> Result<Vec<Step>, Error> {
        self.run_deployment(id, now, feed)?;
        Ok(std::mem::take(&mut self.account(id)?.done))
    }

    fn run_deployment(
        &mut self,
        id: &str,
        now: Timestamp,
        feed: impl FnOnce(&mut Store, &mut Deployment) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.refresh(id)?;
        let account = self
            .accounts
            .get_mut(id)
            .ok_or(Refusal::UnknownDeployment)?;
        // What came of it is in the log, and is read from there. That way nothing
        // is different after a crash.
        feed(&mut self.store, &mut account.deployment)?;
        self.absorb(id, now)
    }

    /// Reads the event log to its end, judges the intents in it, and tells the
    /// strategy about every write that is settled, until nothing new comes up.
    fn absorb(&mut self, id: &str, now: Timestamp) -> Result<(), Error> {
        let mut rounds = 0;
        loop {
            self.read_log(id, now)?;
            let account = self
                .accounts
                .get_mut(id)
                .ok_or(Refusal::UnknownDeployment)?;
            if account.ledger.pause.is_some() && account.deployment.status() == Status::Running {
                let stop = EventPayload::Stop(StopCause::Paused);
                account.deployment.handle(&mut self.store, now, stop)?;
                continue;
            }
            // The log acknowledges delivery when read_log applies this event.
            // A restart between recording and applying it uses the same identity.
            if let Some(update) = account.ledger.ready_terminal() {
                let payload = EventPayload::OrderUpdate(update.clone());
                account.deployment.handle(&mut self.store, now, payload)?;
                continue;
            }
            self.withdraw_orders(id, now)?;
            if self.account(id)?.ledger.ending.is_some() {
                return self.advance_end(id, now);
            }

            let settled = self.store.unreported(id)?;
            if settled.is_empty() {
                return Ok(());
            }
            if rounds == MAX_ROUNDS {
                // The rest waits for the next event, so that the other
                // deployments get their turn.
                let message = "the strategy answers every refusal with another attempt";
                if self.fail(id, now, message)? {
                    continue;
                }
                return Ok(());
            }
            rounds += 1;
            for record in settled {
                let Some(key) = record.key else { continue };
                let result = EventPayload::IntentResult(IntentResult {
                    key,
                    outcome: record
                        .rejection
                        .map_or(IntentOutcome::Accepted, IntentOutcome::Rejected),
                });
                let account = self
                    .accounts
                    .get_mut(id)
                    .ok_or(Refusal::UnknownDeployment)?;
                account.deployment.handle(&mut self.store, now, result)?;
            }
        }
    }

    /// Takes in the event log from the ledger's cursor on.
    fn read_log(&mut self, id: &str, now: Timestamp) -> Result<(), Error> {
        let kill_switch = self.is_stopped();
        let cursor = self.account(id)?.ledger.cursor;
        for entry in self.store.log(id, cursor)? {
            // Not evaluated yet, because of an error.
            let Some(outcome) = entry.outcome else { break };
            let account = self.account(id)?;
            let recovering = account.recovering;
            let (tag, envelope) = (account.tag, account.envelope.clone());
            let mut ledger = account.ledger.clone();
            let mut step = Progress::default();

            ledger.apply(&entry.event);
            // A simulated candle can deliver several fills before its close.
            // Value each at its execution, without changing the mark that the
            // gate uses. A status report in between has no cash or price effect.
            let execution = match &entry.event.payload {
                EventPayload::Fill(fill) if self.simulated => Some(fill),
                _ => None,
            };
            if !self.simulated
                || matches!(
                    &entry.event.payload,
                    EventPayload::Start(_)
                        | EventPayload::Fill(_)
                        | EventPayload::Funding(_)
                        | EventPayload::Liquidation(_)
                        | EventPayload::Quote(_)
                        | EventPayload::CandleClosed(_)
                        | EventPayload::Reconciled { .. }
                )
            {
                pause_at_drawdown_limit(&envelope, &mut ledger, now, execution);
            }
            match &outcome {
                Outcome::Failed(failure) => {
                    if let EventPayload::TimerFired(timer) | EventPayload::TimerMissed(timer) =
                        &entry.event.payload
                    {
                        ledger.lost_timers.push(timer.clone());
                    }
                    let message = failure.to_string();
                    let after = ledger.cursor;
                    ledger.add_pause(after, now, PauseReason::StrategyFailed, message);
                }
                Outcome::Skipped => {}
                Outcome::Evaluated(intents) | Outcome::Controlled { intents, .. } => {
                    if let Some(control) = outcome.control()
                        && ledger.ending.is_none()
                    {
                        ledger.control(control, entry.event.time);
                        step.sync = ledger.ending.is_some();
                    }
                    for intent in intents {
                        if ledger.ending.is_some() {
                            break;
                        }
                        let Some(key) = intent.key() else { continue };
                        let stop = match intent {
                            Intent::PlaceOrder(order) => order.attached_stop.as_ref(),
                            _ => None,
                        };
                        let mut used = false;
                        for key in std::iter::once(key).chain(stop.map(|stop| &stop.key)) {
                            if step
                                .added
                                .iter()
                                .any(|record| record.key.as_ref() == Some(key))
                                || step.attached.iter().any(|(child, _, _)| child == key)
                                || self.store.write_of_key(id, key)?.is_some()
                                || self.store.attached_to(id, key)?.is_some()
                            {
                                used = true;
                                break;
                            }
                        }
                        if used {
                            continue;
                        }
                        let cloid = tag.cloid(id, key.as_str(), 0);
                        let child = stop.map(|stop| {
                            let child = tag.cloid(id, stop.key.as_str(), 1);
                            step.attached.push((stop.key.clone(), child, cloid));
                            child
                        });
                        let verdict =
                            gate::judge(&envelope, kill_switch, &mut ledger, cloid, child, intent);
                        let (state, write, rejection) = match verdict {
                            Ok(write) => {
                                if recovering && let Write::Cancel { key, .. } = &write {
                                    ledger.orders.get_mut(key).unwrap().recovery_cancel = true;
                                }
                                (WriteState::Pending, Some(write), None)
                            }
                            Err(rejection) => (WriteState::Settled, None, Some(rejection)),
                        };
                        step.added.push(WriteRecord {
                            cloid,
                            key: Some(key.clone()),
                            write,
                            state,
                            submitted_at: None,
                            nonce: None,
                            rejection,
                        });
                    }
                }
            }
            if let EventPayload::IntentResult(result) = &entry.event.payload {
                step.reported = Some(result.key.clone());
            }
            if matches!(entry.event.payload, EventPayload::Stop(StopCause::Ended)) {
                ledger.ended_at = Some(entry.event.time);
                ledger.pause = None;
                step.sync = true;
            }
            self.advance(id, now, ledger, &step)?;
            self.account(id)?.done.push(Step {
                event: entry.event,
                outcome,
            });
        }
        Ok(())
    }

    /// Cancels what must not be open: strays, and if the rules say so, whatever
    /// would open a position.
    fn withdraw_orders(&mut self, id: &str, now: Timestamp) -> Result<(), Error> {
        let kill_switch = self.is_stopped();
        let account = self.account(id)?;
        let opening = Standing::of(&account.ledger, kill_switch).withdraws_opening_orders();
        let tag = account.tag;
        let mut ledger = account.ledger.clone();
        let added: Vec<_> = ledger
            .withdraw_orders(now, opening)
            .into_iter()
            .map(|(write, attempt)| {
                let Write::Cancel { key, .. } = &write else {
                    unreachable!("orders are withdrawn by cancelling them")
                };
                WriteRecord {
                    // No key of a strategy can have a space in it.
                    cloid: tag.cloid(id, &format!("withdraw {key} {attempt}"), 0),
                    key: None,
                    write: Some(write),
                    state: WriteState::Pending,
                    submitted_at: None,
                    nonce: None,
                    rejection: None,
                }
            })
            .collect();
        if added.is_empty() {
            return Ok(());
        }
        let step = Progress {
            added,
            ..Progress::default()
        };
        self.advance(id, now, ledger, &step)
    }

    fn is_stopped(&self) -> bool {
        self.is_halted || self.is_kill_switch_engaged()
    }

    fn withdraw_all(&mut self) {
        let ids: Vec<_> = self.accounts.keys().cloned().collect();
        for id in ids {
            // If this fails, the next poll does it.
            drop(self.withdraw_now(&id));
        }
    }

    /// Does not wait for the next event to cancel what must not be open.
    fn withdraw_now(&mut self, id: &str) -> Result<(), Error> {
        self.refresh(id)?;
        let account = self.account(id)?;
        account.ledger.hurry_withdrawals();
        // The log must not get ahead, and nobody may know what time it is.
        let now = account.deployment.last_time();
        self.absorb(id, now)
    }

    /// Pauses a deployment because of its strategy. Tells whether that is new.
    fn fail(&mut self, id: &str, now: Timestamp, message: &str) -> Result<bool, Error> {
        let account = self.account(id)?;
        let mut ledger = account.ledger.clone();
        let after = account.deployment.end_of_log();
        let new = ledger.add_pause(after, now, PauseReason::StrategyFailed, message.to_owned());
        if new {
            self.advance(id, now, ledger, &Progress::default())?;
        }
        Ok(new)
    }

    /// Writes down how a write ended.
    fn settle(
        &mut self,
        id: &str,
        now: Timestamp,
        mut record: WriteRecord,
        rejection: Option<Rejection>,
    ) -> Result<(), Error> {
        let mut ledger = self.account(id)?.ledger.clone();
        if let Some(write) = &record.write {
            let own = record.key.is_none();
            ledger.settle_write(record.cloid, write, now, own, rejection.as_ref());
        }
        record.state = WriteState::Settled;
        record.rejection = rejection;
        let step = Progress {
            moved: Some(record),
            ..Progress::default()
        };
        self.advance(id, now, ledger, &step)
    }

    /// Hyperliquid reports something about an order. If its request has no answer
    /// yet, this is the answer, and the strategy has to hear it first.
    ///
    /// `update` is `None` for a fill. Tells whether the strategy may hear of the
    /// report as well.
    fn settle_by_evidence(
        &mut self,
        id: &str,
        now: Timestamp,
        key: &IntentKey,
        time: Timestamp,
        update: Option<&OrderUpdate>,
    ) -> Result<bool, Error> {
        self.refresh(id)?;
        let attached = self.store.attached_to(id, key)?;
        let record = match attached {
            Some((parent, _)) => self.store.write(parent)?.map(|(_, record)| record),
            None => self.store.write_of_key(id, key)?,
        }
        .filter(|record| matches!(record.write, None | Some(Write::Place(_))))
        .ok_or_else(|| Error::Unexpected(format!("there is no order {key}")))?;
        if record.state == WriteState::Settled {
            if record.rejection.is_some() {
                if let Some((_, child)) = attached
                    && let Some(Write::Place(parent)) = &record.write
                    && let Some(stop) = parent.attached_order()
                {
                    let child = WriteRecord {
                        cloid: child,
                        key: Some(key.clone()),
                        write: Some(Write::Place(stop)),
                        ..record.clone()
                    };
                    self.stray(id, now, &child, time, update)?;
                } else {
                    self.stray(id, now, &record, time, update)?;
                }
                return Ok(
                    update.is_some_and(|update| update.status == OrderStatus::Rejected)
                        && record
                            .rejection
                            .as_ref()
                            .is_some_and(|rejection| rejection.by == RejectedBy::Venue),
                );
            }
            // A lookup can report the end before the feed catches up. A bound
            // order keeps its id even after its last fill leaves the ledger.
            if update.is_some_and(|update| !update.status.is_final()) {
                let ledger = &self.account(id)?.ledger;
                if ledger.order_id(key).is_some()
                    && ledger.orders.get(key).is_none_or(|order| order.is_over())
                {
                    return Ok(false);
                }
            }
            return Ok(true);
        }
        // A child's rejection ends only the stop. It is evidence that the
        // parent action reached the venue, just like any other child report.
        if attached.is_none()
            && let Some(update) = update.filter(|update| update.status == OrderStatus::Rejected)
        {
            let detail = &update.detail;
            let rejection = Rejection {
                by: RejectedBy::Venue,
                code: detail.clone(),
                message: format!("Hyperliquid refused the order: {detail}"),
            };
            self.settle(id, now, record, Some(rejection))?;
            self.absorb(id, now)?;
            return Ok(true);
        }
        self.settle(id, now, record, None)?;
        self.absorb(id, now)?;
        Ok(true)
    }

    /// Hyperliquid reports something about an order that the strategy was told does
    /// not exist. The strategy cannot be told otherwise, so the deployment is
    /// paused and the order cancelled.
    fn stray(
        &mut self,
        id: &str,
        now: Timestamp,
        record: &WriteRecord,
        time: Timestamp,
        update: Option<&OrderUpdate>,
    ) -> Result<(), Error> {
        let Some(key) = &record.key else {
            return Ok(());
        };
        let mut ledger = self.account(id)?.ledger.clone();
        // The positions of the latest start have everything that was filled before.
        let is_recent = time > ledger.started_at;
        let differs = match update.map(|update| update.status) {
            // As expected.
            Some(OrderStatus::Rejected) => return Ok(()),
            Some(OrderStatus::Canceled) => {
                ledger.remove_stray(key);
                false
            }
            Some(OrderStatus::Filled) => {
                ledger.remove_stray(key);
                is_recent
            }
            Some(OrderStatus::Open | OrderStatus::Triggered) => match &record.write {
                Some(Write::Place(terms)) => ledger.add_stray(record.cloid, terms),
                _ => true,
            },
            None => is_recent,
        };
        self.advance(id, now, ledger, &Progress::default())?;
        if differs {
            let message = format!("the order {key} exists, although it was given up");
            // In force even if it is not stored. After a restart, reconciliation
            // finds the difference again.
            let _ = self.pause(id, now, PauseReason::PositionMismatch, &message)?;
        }
        Ok(())
    }

    /// Takes in a price that is not in the deployment's log.
    fn follow_price(
        &mut self,
        id: &str,
        now: Timestamp,
        market: &str,
        price: Decimal,
        time: Timestamp,
    ) -> Result<(), Error> {
        self.refresh(id)?;
        let account = self.account(id)?;
        let mut ledger = account.ledger.clone();
        ledger.set_price(market, price, time);
        self.record_price(id, now, ledger)
    }

    fn record_price(&mut self, id: &str, now: Timestamp, mut ledger: Ledger) -> Result<(), Error> {
        pause_at_drawdown_limit(&self.account(id)?.envelope, &mut ledger, now, None);
        self.advance(id, now, ledger, &Progress::default())
    }
}

fn attached_cloid(tag: Tag, id: &str, write: &Write) -> Option<Cloid> {
    let Write::Place(order) = write else {
        return None;
    };
    order
        .attached_stop
        .as_ref()
        .map(|stop| tag.cloid(id, stop.key.as_str(), 1))
}

fn pause_at_drawdown_limit(
    envelope: &Envelope,
    ledger: &mut Ledger,
    now: Timestamp,
    execution: Option<&keeper_events::Fill>,
) {
    if ledger.check_drawdown(
        envelope.allocated_usdc,
        envelope.max_drawdown_percent,
        execution,
    ) {
        let message = format!(
            "the equity fell by {}% from its highest value",
            envelope.max_drawdown_percent.normalize()
        );
        ledger.add_pause(ledger.cursor, now, PauseReason::DrawdownLimit, message);
    }
}

fn durability<E>(result: &Result<(), E>) -> Durability {
    match result {
        Ok(()) => Durability::Stored,
        Err(_) => Durability::InMemoryOnly,
    }
}
