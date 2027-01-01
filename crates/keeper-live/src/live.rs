//! The loop that keeps everything going.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::convert::Infallible;
use std::fmt;
use std::future::pending;
use std::pin::pin;
use std::rc::Rc;
use std::time::Duration;

use futures_util::FutureExt;
use futures_util::future::LocalBoxFuture;
use futures_util::stream::{FuturesUnordered, StreamExt};
use keeper_engine::{
    Answer, Approved, Circumstances, Command, Durability, EndCheck, Engine, Envelope, Error,
    Instruction, Ledger, Loosening, Obstacle, OpenWrites, Origin, Outcome, PauseReason, Request,
    Step, StopId, Tightening, Verdict, Write, clock as machine,
};
use keeper_events::{
    CandleInterval, Decimal, EventPayload, Fill, Funding, Intent, IntentKey, IntentOutcome,
    OrderUpdate, Timestamp,
};
use keeper_hyperliquid::{Builder, Cloid, Status};
use keeper_hyperliquid_client::{CandleConfig, Event, FeedConfig, ReadError, SendError};
use tokio::select;
use tokio::sync::oneshot;
use tokio::time::{Instant, sleep};

use crate::action::{self, OPENING_LIFETIME_MS};
use crate::builder;
use crate::clock::{Clock, Reading};
use crate::exchange::{Events, Exchange};
use crate::outcome;
use crate::reconcile::{Snapshot, differences};
use crate::remote::{Commands, Order};
use crate::start::{Approval, NewDeployment, NotReady, Readings};

const CHECK_CLOCK_EVERY: Duration = Duration::from_secs(60);
const RECONCILE_EVERY: Duration = Duration::from_secs(5 * 60);
const READ_FEE_EVERY: Duration = Duration::from_secs(5 * 60);
/// Hyperliquid pays once an hour.
const READ_FUNDING_EVERY: Duration = Duration::from_secs(5 * 60);
/// A deployment that ended longer ago than this has all its funding, or never gets it.
const FUNDING_AFTER_END_MS: u64 = 7 * 24 * 60 * 60 * 1000;
const NOTE_PROGRESS_EVERY: Duration = Duration::from_secs(60);
/// How long a command may wait for Hyperliquid. Whoever gave it has moved on by then,
/// and must not be surprised by a trade.
const DECIDE_WITHIN: Duration = Duration::from_secs(30);
const TELL_PRICES_EVERY: Duration = Duration::from_secs(1);
/// Before a question that failed is asked again.
const RETRY: Duration = Duration::from_secs(3);
/// The shortest time between two comparisons, however much gives rise to them.
const RECONCILE_AT_MOST_EVERY: Duration = Duration::from_secs(10);
/// How long a comparison waits for requests that are being looked up. Almost all are
/// settled by then. One that is not must not keep it from ever being made.
const LONGEST_SEARCH: Duration = Duration::from_secs(60);
/// The longest time between two looks at the same request.
const LONGEST_RETRY: Duration = Duration::from_secs(30);

/// How often in a row the same difference has to be there before it counts. A trade
/// can be in the position already while its report is still on the way.
const CONFIRMATIONS: u32 = 3;
/// How often in a row there has to be some difference, if it is another one each
/// time.
const CHANGING_CONFIRMATIONS: u32 = 10;

/// Reports of Hyperliquid may arrive this much later than others of the same time.
const LATE_REPORTS_MS: u64 = 10_000;
/// How far to go back when listening begins again.
const OVERLAP_MS: u64 = 60_000;

/// Where the lines for the log of the program go.
pub type Report = Box<dyn FnMut(&str)>;

/// Is shown the engine after everything that may have changed it.
pub type Observer = Box<dyn FnMut(&Engine)>;

#[derive(Debug)]
pub enum LiveError {
    Engine(Error),
    Read(ReadError),
    NotReady(NotReady),
    /// There will be no more reports from Hyperliquid. This is a bug.
    FeedEnded,
}

impl fmt::Display for LiveError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Engine(error) => error.fmt(f),
            Self::Read(error) => write!(f, "Hyperliquid did not answer: {error}"),
            Self::NotReady(reason) => {
                let code = reason.code();
                write!(f, "the deployment was not started: {reason} [{code}]")
            }
            Self::FeedEnded => f.write_str("the connection to Hyperliquid ended for good"),
        }
    }
}

impl std::error::Error for LiveError {}

impl From<Error> for LiveError {
    fn from(error: Error) -> Self {
        Self::Engine(error)
    }
}

impl From<ReadError> for LiveError {
    fn from(error: ReadError) -> Self {
        Self::Read(error)
    }
}

impl From<NotReady> for LiveError {
    fn from(reason: NotReady) -> Self {
        Self::NotReady(reason)
    }
}

/// Something that was waited for.
enum Done {
    Sent(Request, Result<Vec<Status>, SendError>),
    LookedUp(Cloid, Result<outcome::Lookup, String>),
    Clock(Reading),
    NoClock(ReadError),
    Compared(Result<Snapshot, ReadError>),
    ApprovedFee(Result<u32, ReadError>),
    /// What was paid up to this time.
    Funding(Timestamp, Result<Vec<Funding>, ReadError>),
    Approval(Result<Approval, ReadError>),
    /// For the wish with this number.
    Readings(u64, Box<Result<Readings, ReadError>>),
}

/// A command that can lead to a trade and is not decided yet.
struct Wish {
    number: u64,
    command: Box<Approved>,
    answer: oneshot::Sender<Option<Verdict>>,
    until: Instant,
    is_reading: bool,
    readings: Option<Readings>,
    /// The fills of the deployment when reading began.
    fills: Option<u64>,
    /// A fresh account read disagreed with the book. Wait for the regular
    /// reconciliation to catch up before reading for this command again.
    awaiting_comparison: bool,
}

/// Something for the engine.
struct News {
    deployment: String,
    payload: EventPayload,
    /// For the log, if it is new to the engine as well. After a restart, some of it
    /// is not.
    line: Option<String>,
}

/// A request that has to be looked up.
struct Search {
    since: Instant,
    looks: u32,
    is_running: bool,
}

/// How far the comparison with the ledger is.
struct Comparison {
    /// Nothing is sent before the first one after a start of the program is done.
    is_done_once: bool,
    is_running: bool,
    next: Instant,
    /// Not before this time, whatever happens.
    earliest: Instant,
    suspicions: BTreeMap<String, Suspicion>,
    /// The attempts already waiting for a fresh read when it began.
    endings: Vec<EndCheck>,
    /// Only orders already ended when the read began can be confirmed by it.
    remainders: BTreeMap<String, Vec<IntentKey>>,
    recovering: BTreeMap<String, u64>,
}

/// A deployment that may differ from what Hyperliquid has.
#[derive(Default)]
struct Suspicion {
    difference: String,
    /// How often in a row it was this difference.
    same: u32,
    /// How often in a row it was any.
    any: u32,
}

/// An [`Engine`] at work.
///
/// Runs on one thread. Where the program is stopped makes no difference: the engine
/// has everything on disk that is needed to go on.
pub struct Live<X: Exchange> {
    engine: Engine,
    exchange: Rc<X>,
    commands: Commands,
    /// Decided one after the other, in the order they came.
    wishes: VecDeque<Wish>,
    last_wish: u64,
    /// Deployments that may open something right now. Whatever still waits for its
    /// turn to be sent looks at this.
    may_open: Rc<RefCell<BTreeSet<String>>>,
    report: Report,
    observer: Option<Observer>,
    wall: Rc<dyn Fn() -> Timestamp>,
    opening_lifetime: u64,
    began: Instant,
    clock: Clock,
    is_reading_clock: bool,
    next_reading: Instant,
    /// The numbers that actions name markets by.
    assets: BTreeMap<String, (u32, u32)>,
    feed: Option<X::Events>,
    /// Whether the feed is connected and has delivered everything up to now.
    is_live: bool,
    /// The machine was asleep, or its clock was changed. What the feed says about
    /// itself is worth nothing then: its own clock stood still, so it does not
    /// notice a dead connection in time.
    is_feed_doubtful: bool,
    last_candles: BTreeMap<(String, CandleInterval), Timestamp>,
    /// Reports about orders of which it could not be told whose they are, because
    /// the store did not work.
    unsorted: VecDeque<Event>,
    /// A fill can beat the reply that names its venue id. Hold it until
    /// the reply, another update or the next comparison binds that id.
    unbound: BTreeMap<u64, Vec<Event>>,
    /// What the engine was not told yet.
    events: VecDeque<News>,
    answers: VecDeque<(Cloid, Answer)>,
    prices: BTreeMap<String, Decimal>,
    next_prices: Instant,
    next_progress: Instant,
    work: FuturesUnordered<LocalBoxFuture<'static, Done>>,
    in_flight: usize,
    searches: BTreeMap<Cloid, Search>,
    comparison: Comparison,
    /// The highest builder fee the account approved. `None` until it was read.
    approved_fee: Option<u32>,
    is_reading_fee: bool,
    next_fee: Instant,
    is_reading_funding: bool,
    next_funding: Instant,
    /// Deployments that ended and have all their funding.
    paid_out: BTreeSet<String>,
    reported_pauses: BTreeMap<String, StopId>,
    /// The latest error, so that the same one is not reported over and over.
    trouble: Option<String>,
}

impl<X: Exchange> Live<X> {
    /// Takes over an engine whose deployments are all
    /// [loaded](Engine::load), and begins to listen. Waits until Hyperliquid can be
    /// reached, and does what `commands` say meanwhile.
    pub async fn new(
        engine: Engine,
        exchange: X,
        commands: Commands,
        report: Report,
    ) -> Result<Self, Error> {
        Self::with_clock(engine, exchange, commands, report, Rc::new(machine::now)).await
    }

    pub(crate) async fn with_clock(
        mut engine: Engine,
        exchange: X,
        mut commands: Commands,
        report: Report,
        wall: Rc<dyn Fn() -> Timestamp>,
    ) -> Result<Self, Error> {
        let report = RefCell::new(report);
        let markets = {
            let mut markets = pin!(async {
                loop {
                    match exchange.markets().await {
                        Ok(markets) => return markets,
                        Err(error) => {
                            let line = format!("cannot read the markets, trying again: {error}");
                            report.borrow_mut()(&line);
                            sleep(RETRY).await;
                        }
                    }
                }
            });
            loop {
                select! {
                    biased;
                    Some(order) = commands.0.recv() => {
                        let line = match order.instruction {
                            Instruction::Tighten(command) => {
                                carry_out(&mut engine, None, wall(), &command, order.answer)
                            }
                            Instruction::Loosen(command) => {
                                let _ = order.answer.send(None);
                                let what = describe_wish(&command);
                                format!("{what} was not carried out: Hyperliquid cannot be reached yet")
                            }
                        };
                        report.borrow_mut()(&line);
                    }
                    markets = &mut markets => break markets,
                }
            }
        };
        let report = report.into_inner();
        let now = Instant::now();
        let mut live = Self {
            engine,
            exchange: Rc::new(exchange),
            commands,
            wishes: VecDeque::new(),
            last_wish: 0,
            may_open: Rc::default(),
            report,
            observer: None,
            wall,
            opening_lifetime: OPENING_LIFETIME_MS,
            began: now,
            clock: Clock::default(),
            is_reading_clock: false,
            next_reading: now,
            assets: BTreeMap::new(),
            feed: None,
            is_live: false,
            is_feed_doubtful: false,
            last_candles: BTreeMap::new(),
            unsorted: VecDeque::new(),
            unbound: BTreeMap::new(),
            events: VecDeque::new(),
            answers: VecDeque::new(),
            prices: BTreeMap::new(),
            next_prices: now,
            next_progress: now,
            work: FuturesUnordered::new(),
            in_flight: 0,
            searches: BTreeMap::new(),
            comparison: Comparison {
                is_done_once: false,
                is_running: false,
                next: now,
                earliest: now,
                suspicions: BTreeMap::new(),
                endings: Vec::new(),
                remainders: BTreeMap::new(),
                recovering: BTreeMap::new(),
            },
            approved_fee: None,
            is_reading_fee: false,
            next_fee: now,
            is_reading_funding: false,
            next_funding: now,
            paid_out: BTreeSet::new(),
            reported_pauses: BTreeMap::new(),
            trouble: None,
        };
        live.assets.extend(
            markets
                .into_iter()
                .map(|market| (market.name, (market.asset, market.size_decimals))),
        );
        live.listen()?;
        live.read_approval();
        Ok(live)
    }

    /// Changes how long Hyperliquid accepts requests that open something. For tests
    /// that need one to be too late.
    pub const fn set_opening_lifetime(&mut self, milliseconds: u64) {
        self.opening_lifetime = milliseconds;
    }

    /// Shows the engine to `observer` in every [`Live::step`].
    pub fn observe(&mut self, observer: Observer) {
        self.observer = Some(observer);
    }

    #[must_use]
    pub const fn engine(&self) -> &Engine {
        &self.engine
    }

    /// Goes on until something is wrong that waiting does not cure.
    pub async fn run(mut self) -> Result<Infallible, LiveError> {
        loop {
            self.step().await?;
        }
    }

    /// Checks whether a new deployment can start, and starts it. The deployments
    /// that exist come first: until they are compared with Hyperliquid, this waits.
    /// Everything else goes on meanwhile.
    pub async fn start(&mut self, by: Origin, new: NewDeployment) -> Result<(), LiveError> {
        while !self.comparison.is_done_once || self.now().is_none() {
            self.step().await?;
        }
        if !self.clock.is_right() {
            return Err(NotReady::ClockIsWrong(self.clock.ahead()).into());
        }
        let exchange = self.exchange.clone();
        let readings = self
            .meanwhile(Readings::read(&*exchange, &new.envelope.markets))
            .await??;
        self.check_approval(&readings.approval)??;
        let markets = readings.facts.check(&new, &self.running())?;
        self.approved_fee = readings.approved_fee.or(self.approved_fee);
        let now = loop {
            match self.now() {
                Some(now) => break now,
                None => self.step().await?,
            }
        };
        if self.engine.deployments().next().is_none() {
            self.engine.set_heard_until(now, now)?;
        }
        let NewDeployment {
            id,
            strategy,
            envelope,
            params,
        } = new;
        let steps =
            self.engine
                .start(by, &id, now, strategy, envelope, &params, markets, vec![])?;
        self.say(&id, "started");
        self.report_steps(&id, &steps);
        self.listen()?;
        Ok(())
    }

    /// Goes on until `work` is done. Nothing that stops a deployment may have to wait
    /// for it.
    async fn meanwhile<T>(&mut self, work: impl Future<Output = T>) -> Result<T, LiveError> {
        let mut work = pin!(work);
        loop {
            select! {
                biased;
                done = &mut work => return Ok(done),
                // Loses nothing when it is dropped while it waits.
                stepped = self.step() => stepped?,
            }
        }
    }

    /// Waits for something to happen and does what follows from it. This is what
    /// [`Live::run`] does over and over.
    pub async fn step(&mut self) -> Result<(), LiveError> {
        self.turn();
        if let Some(observer) = &mut self.observer {
            observer(&self.engine);
        }
        let nap = match self.now() {
            Some(now) => machine::nap(now, self.engine.next_timer()),
            None => machine::nap(0, None),
        };
        let event = async {
            match &mut self.feed {
                Some(feed) => feed.next().await,
                None => pending().await,
            }
        };
        select! {
            Some(order) = self.commands.0.recv() => self.obey(order),
            event = event => {
                let event = event.ok_or(LiveError::FeedEnded)?;
                self.hear(event);
            }
            Some(done) = self.work.next() => self.finish(done),
            // Never zero, or a timer that cannot go off would keep the machine busy.
            () = sleep(nap.max(Duration::from_millis(10))) => {}
        }
        Ok(())
    }

    fn obey(&mut self, order: Order) {
        match order.instruction {
            Instruction::Tighten(command) => {
                let (known, wall) = (self.now(), (self.wall)());
                let line = carry_out(&mut self.engine, known, wall, &command, order.answer);
                self.note_stops();
                self.log(&line);
            }
            Instruction::Loosen(command) => {
                self.last_wish += 1;
                self.wishes.push_back(Wish {
                    number: self.last_wish,
                    command,
                    answer: order.answer,
                    until: Instant::now() + DECIDE_WITHIN,
                    is_reading: false,
                    readings: None,
                    fills: None,
                    awaiting_comparison: false,
                });
            }
        }
    }

    // ---- What can lead to a trade ----

    /// Goes on with the commands that are not decided yet, as far as that is possible
    /// without waiting. `now` is `None` while nobody knows what time it is.
    fn decide(&mut self, now: Option<Timestamp>) {
        while let Some(mut wish) = self.wishes.pop_front() {
            let what = describe_wish(&wish.command);
            let verdict = if Instant::now() >= wish.until {
                self.log(&format!("{what} was given up: it took too long"));
                None
            } else {
                match now.map(|now| self.try_to_decide(now, &mut wish)) {
                    None | Some(Ok(None)) => return self.wishes.push_front(wish),
                    Some(Ok(Some(verdict))) => {
                        self.log(&describe_verdict(&what, &verdict));
                        Some(verdict)
                    }
                    Some(Err(error)) => {
                        self.log(&format!("{what} failed: {error}"));
                        None
                    }
                }
            };
            // Whoever asked may be gone.
            let _ = wish.answer.send(verdict);
        }
    }

    /// `None` if it has to wait.
    fn try_to_decide(
        &mut self,
        now: Timestamp,
        wish: &mut Wish,
    ) -> Result<Option<Verdict>, LiveError> {
        // What can be said at once does not wait for Hyperliquid.
        if let Some(verdict) = self.engine.examine(now, &wish.command)? {
            return Ok(Some(verdict));
        }
        let (is_quiet, markets) = match &wish.command.what {
            Loosening::ReleaseKillSwitch | Loosening::Close { .. } => {
                return self.loosen(now, &wish.command, Circumstances::default());
            }
            Loosening::Start { envelope, .. } => (true, &envelope.markets),
            // While something is on its way, the positions may differ by it.
            Loosening::Resume {
                deployment,
                envelope,
                ..
            } => (self.is_quiet_about(deployment)?, &envelope.markets),
        };
        if !is_quiet || !self.comparison.is_done_once || wish.awaiting_comparison {
            // Whatever was read is too old by then.
            wish.readings = None;
            return Ok(None);
        }
        let fills = match &wish.command.what {
            Loosening::Resume { deployment, .. } => {
                self.engine.ledger(deployment).map(|ledger| ledger.fills)
            }
            _ => None,
        };
        // Positions from before a fill would be taken for a change by the user.
        let readings = wish.readings.take().filter(|_| wish.fills == fills);
        if let Some(readings) = readings {
            if let Loosening::Resume { deployment, .. } = &wish.command.what
                && self
                    .engine
                    .deployment(deployment)
                    .is_some_and(|d| d.manifest().recovery)
                && self.engine.ledger(deployment).is_some_and(|ledger| {
                    !readings.facts.matches_ledger(ledger)
                        || self.comparison.suspicions.contains_key(deployment)
                })
            {
                wish.awaiting_comparison = true;
                self.compare_now();
                return Ok(None);
            }
            let circumstances = self.circumstances(&wish.command, &readings)?;
            return self.loosen(now, &wish.command, circumstances);
        }
        if !wish.is_reading {
            (wish.is_reading, wish.fills) = (true, fills);
            let (exchange, number) = (self.exchange.clone(), wish.number);
            let markets = markets.clone();
            let read = async move {
                let readings = Readings::read(&*exchange, &markets).await;
                Done::Readings(number, Box::new(readings))
            };
            self.work.push(read.boxed_local());
        }
        Ok(None)
    }

    fn is_quiet_about(&self, id: &str) -> Result<bool, Error> {
        Ok(self.engine.settled_for_resume(id)?
            && self.engine.open_writes(id)? == OpenWrites::default()
            && self
                .engine
                .ledger(id)
                .is_none_or(|ledger| ledger.awaiting_comparison().next().is_none())
            && self.events.iter().all(|news| news.deployment != id)
            && self.unsorted.is_empty()
            && self.unbound.is_empty()
            && self.answers.is_empty())
    }

    /// Judges what was read, for a start or a resumption.
    fn circumstances(
        &mut self,
        command: &Approved,
        readings: &Readings,
    ) -> Result<Circumstances, LiveError> {
        self.approved_fee = readings.approved_fee.or(self.approved_fee);
        let facts = &readings.facts;
        let found = match &command.what {
            Loosening::ReleaseKillSwitch | Loosening::Close { .. } => {
                return Ok(Circumstances::default());
            }
            Loosening::Start { envelope, .. } => {
                if let Err(reason) = facts.check_all_unused(&envelope.markets) {
                    self.log(&format!("{}: {reason}", describe_wish(command)));
                    return Ok(Circumstances {
                        obstacle: Some(Obstacle::MarketInUse),
                        ..Circumstances::default()
                    });
                }
                self.check_account(readings)?.and_then(|()| {
                    let new = self.new_deployment(command);
                    new.map_or(Ok(Vec::new()), |new| facts.check(&new, &self.running()))
                })
            }
            Loosening::Resume { envelope, .. } => self
                .check_account(readings)?
                .and_then(|()| facts.infos(&envelope.markets)),
        };
        let (markets, obstacle) = match found {
            Ok(markets) => (markets, None),
            Err(reason) => {
                self.log(&format!("{}: {reason}", describe_wish(command)));
                (Vec::new(), Some(Obstacle::NotReady(reason.code())))
            }
        };
        let positions = match &command.what {
            Loosening::Resume { envelope, .. } => facts.positions(&envelope.markets),
            _ => Vec::new(),
        };
        Ok(Circumstances {
            markets,
            positions,
            obstacle,
        })
    }

    /// Whether the account can trade at all.
    fn check_account(&mut self, readings: &Readings) -> Result<Result<(), NotReady>, Error> {
        let approval = self.check_approval(&readings.approval)?;
        Ok(approval.and_then(|()| {
            if self.clock.is_right() {
                Ok(())
            } else {
                Err(NotReady::ClockIsWrong(self.clock.ahead()))
            }
        }))
    }

    /// The limits of the deployments that have not ended.
    fn running(&self) -> Vec<&Envelope> {
        self.engine
            .deployments()
            .filter(|id| {
                self.engine
                    .deployment(id)
                    .is_some_and(|it| it.status() != keeper_engine::Status::Ended)
            })
            .filter_map(|id| self.engine.envelope(id))
            .collect()
    }

    /// `None` if it is no start, or not one of a strategy that is installed.
    fn new_deployment(&self, command: &Approved) -> Option<NewDeployment> {
        let Loosening::Start {
            deployment,
            envelope,
            params,
        } = &command.what
        else {
            return None;
        };
        Some(NewDeployment {
            id: deployment.clone(),
            strategy: self.engine.installed_version(&envelope.strategy)?,
            envelope: envelope.clone(),
            params: params.clone(),
        })
    }

    fn loosen(
        &mut self,
        now: Timestamp,
        command: &Approved,
        circumstances: Circumstances,
    ) -> Result<Option<Verdict>, LiveError> {
        let is_first = self.engine.deployments().next().is_none();
        if is_first && matches!(command.what, Loosening::Start { .. }) {
            self.engine.set_heard_until(now, now)?;
        }
        let (verdict, steps) = self.engine.loosen(now, command, circumstances)?;
        if matches!(
            verdict,
            Verdict::Accepted(_)
                | Verdict::End {
                    repeated: false,
                    ..
                }
        ) {
            match &command.what {
                Loosening::ReleaseKillSwitch => {}
                Loosening::Close { .. } => self.note_stops(),
                Loosening::Start { deployment, .. } => {
                    self.report_steps(deployment, &steps);
                    // It is started, so what goes wrong here is tried again.
                    if let Err(error) = self.listen() {
                        self.is_feed_doubtful = true;
                        self.trouble(&error.to_string());
                    }
                }
                Loosening::Resume { deployment, .. } => {
                    self.comparison.suspicions.remove(deployment);
                    self.report_steps(deployment, &steps);
                }
            }
        }
        Ok(Some(verdict))
    }

    /// Lets everything know that waits for its turn to be sent.
    fn note_stops(&self) {
        let ids = self.engine.deployments();
        let ids = ids.filter(|id| self.engine.may_open(id));
        self.may_open.replace(ids.map(str::to_owned).collect());
    }

    /// `None` while nobody knows what time it is.
    fn now(&self) -> Option<Timestamp> {
        let wall = (self.wall)();
        self.clock
            .is_known(wall, self.began.elapsed())
            .then(|| self.clock.now(wall))
    }

    /// Begins to listen to everything the deployments need. Reports about orders
    /// begin where the last connection or the last run ended, candles only where the
    /// last connection did.
    fn listen(&mut self) -> Result<(), Error> {
        let (mut candles, mut prices) = (BTreeMap::new(), Vec::new());
        for id in self.engine.deployments() {
            let Some(deployment) = self.engine.deployment(id) else {
                continue;
            };
            for entry in &deployment.declared().markets {
                prices.push(entry.market.clone());
                for channel in &entry.channels {
                    if let keeper_engine::manifest::Channel::Candle { interval } = channel {
                        let key = (entry.market.clone(), *interval);
                        let after = self.last_candles.get(&key).copied();
                        candles.insert(key, after);
                    }
                }
            }
        }
        if prices.is_empty() {
            return Ok(());
        }
        let since = match self.engine.store().heard_until().map_err(Error::from)? {
            Some(time) => time.saturating_sub(OVERLAP_MS),
            None => 0,
        };
        self.is_live = false;
        self.feed = Some(
            self.exchange.listen(FeedConfig {
                user: self.exchange.account(),
                since,
                candles: candles
                    .into_iter()
                    .map(|((market, interval), after)| CandleConfig {
                        market,
                        interval,
                        after,
                    })
                    .collect(),
                prices,
            }),
        );
        Ok(())
    }

    // ---- What comes in ----

    fn hear(&mut self, event: Event) {
        match event {
            Event::Live => {
                self.is_live = true;
                self.log("connected to Hyperliquid");
                self.compare_now();
            }
            Event::Down { reason } => {
                self.is_live = false;
                self.engine.reconnect();
                self.comparison.recovering.clear();
                self.comparison.earliest = Instant::now();
                self.note_stops();
                self.log(&format!("no connection to Hyperliquid: {reason}"));
            }
            Event::HistoryLost { what } => {
                self.log(&format!("Hyperliquid no longer has all {what:?}"));
                self.compare_now();
            }
            Event::Fill(fill) => {
                // The parts of a TWAP order have no key: Keeper places none.
                if fill.twap_id.is_some() {
                    self.compare_now();
                    return;
                }
                let order = fill.cloid;
                let Ok(owner) = self.owner(order, fill.order_id, &fill.market, fill.time) else {
                    self.unsorted.push_back(Event::Fill(fill));
                    return;
                };
                let Some((id, key)) = owner else {
                    if order.is_none() {
                        self.unbound
                            .entry(fill.order_id)
                            .or_default()
                            .push(Event::Fill(fill));
                    }
                    return;
                };
                let line = format!(
                    "fill {} of order {} ({key}): {:?} {} {} at {}, fee {} {}",
                    fill.trade_id,
                    fill.order_id,
                    fill.side,
                    fill.size,
                    fill.market,
                    fill.price,
                    fill.fee,
                    fill.fee_token
                );
                let fill = Fill {
                    order: key,
                    market: fill.market,
                    side: fill.side,
                    price: fill.price,
                    size: fill.size,
                    fee: fill.fee,
                    fee_token: fill.fee_token,
                    closed_pnl: fill.closed_pnl,
                    liquidity: fill.liquidity,
                    trade_id: fill.trade_id,
                    time: fill.time,
                };
                self.events.push_back(News {
                    deployment: id,
                    payload: EventPayload::Fill(fill),
                    line: Some(line),
                });
            }
            Event::OrderUpdate(update) => {
                let Ok(owner) =
                    self.owner(update.cloid, update.order_id, &update.market, update.time)
                else {
                    self.unsorted.push_back(Event::OrderUpdate(update));
                    return;
                };
                let Some((id, key)) = owner else {
                    if update.cloid.is_none() {
                        self.unbound
                            .entry(update.order_id)
                            .or_default()
                            .push(Event::OrderUpdate(update));
                    }
                    return;
                };
                let line = format!("order {} ({key}) is {}", update.order_id, update.detail);
                // A name that is new to this version. The comparison finds out what
                // it means for the position.
                let Some(status) = update.status else {
                    self.say(&id, &line);
                    self.compare_now();
                    return;
                };
                if status.is_final() {
                    self.compare_now();
                }
                let update = OrderUpdate {
                    order: key,
                    market: update.market,
                    status,
                    remaining_size: update.remaining_size,
                    detail: update.detail,
                    time: update.time,
                };
                self.events.push_back(News {
                    deployment: id,
                    payload: EventPayload::OrderUpdate(update),
                    line: Some(line),
                });
            }
            Event::CandleClosed(candle) => {
                let key = (candle.market.clone(), candle.interval);
                self.last_candles.insert(key, candle.open_time);
                // A backfilled close cannot price an order ahead of a fresh
                // recovery mark. Fills and order updates still go through.
                let wanted: Vec<_> = self
                    .engine
                    .deployments()
                    .filter(|id| !self.engine.recovering(id))
                    .filter(|id| {
                        self.engine.deployment(id).is_some_and(|deployment| {
                            deployment
                                .declared()
                                .wants_candles(&candle.market, candle.interval)
                        })
                    })
                    .map(str::to_owned)
                    .collect();
                self.events.extend(wanted.into_iter().map(|id| News {
                    deployment: id,
                    payload: EventPayload::CandleClosed(candle.clone()),
                    line: None,
                }));
            }
            Event::MarkPrice { market, price } => {
                self.prices.insert(market, price);
            }
            Event::Unreadable { message } => {
                self.log(&format!("cannot read what Hyperliquid reports: {message}"));
                // It may have been a trade.
                self.compare_now();
            }
            Event::CandlesLost { market, interval } => {
                self.log(&format!("some {interval} candles of {market} are missing"));
            }
            Event::CandlesDelayed {
                market,
                interval,
                reason,
            } => self.log(&format!(
                "the {interval} candles of {market} are late: {reason}"
            )),
            Event::CandlesRefused {
                market,
                interval,
                message,
            } => self.log(&format!(
                "there are no {interval} candles of {market}: {message}"
            )),
            Event::PricesRefused { market, message } => self.log(&format!(
                "there are no prices of {market}, so a drawdown limit there only follows its \
                 candles: {message}"
            )),
            other => self.log(&format!("ignored: {other:?}")),
        }
    }

    /// Whose order it is. If it is nobody's, somebody else trades in the account,
    /// and maybe in a market of a deployment.
    fn owner(
        &mut self,
        order: Option<Cloid>,
        oid: u64,
        market: &str,
        time: Timestamp,
    ) -> Result<Option<(String, IntentKey)>, Error> {
        let owner = match order {
            Some(cloid) => self.engine.owner(cloid)?,
            None => self.engine.owner_by_id(oid),
        };
        if let Some((id, key)) = owner {
            // Another installation can have used this client id earlier.
            if self.engine.ledger(&id).is_some_and(|ledger| {
                time.saturating_add(crate::MAX_SKEW_MS) < ledger.deployed_at()
            }) {
                return Ok(None);
            }
            if let Some(cloid) = order {
                match self.bind(cloid, oid) {
                    Err(error @ Error::Unexpected(_)) => {
                        self.trouble(&error.to_string());
                        return Ok(None);
                    }
                    result => result?,
                }
            }
            return Ok(Some((id, key)));
        }
        // One that is paused for that already does not have to be compared again.
        let is_in_use = self.engine.deployments().any(|id| {
            self.engine.ledger(id).is_some_and(|ledger| {
                ledger.markets().contains_key(market) && !is_known_to_differ(ledger)
            })
        });
        if is_in_use {
            self.compare_now();
        }
        Ok(None)
    }

    fn bind(&mut self, cloid: Cloid, oid: u64) -> Result<(), Error> {
        let now = (self.wall)();
        if let Err(error) = self.engine.bind_order(now, cloid, oid) {
            if matches!(error, Error::Unexpected(_))
                && let Some((id, _)) = self.engine.owner(cloid)?
            {
                let _ = self.engine.pause(
                    &id,
                    now,
                    PauseReason::PositionMismatch,
                    &error.to_string(),
                )?;
            }
            return Err(error);
        }
        if self.unbound.contains_key(&oid)
            && self.engine.owner_by_id(oid).is_some()
            && let Some(events) = self.unbound.remove(&oid)
        {
            for event in events {
                self.hear(event);
            }
        }
        Ok(())
    }

    fn finish(&mut self, done: Done) {
        match done {
            Done::Sent(request, result) => {
                let id = request.id;
                if let Ok(statuses) = &result {
                    if let (Some(child), [Status::Filled { .. }, Status::WaitingForTrigger]) =
                        (request.attached_cloid, statuses.as_slice())
                        && let Err(error) = self.engine.activate_stop((self.wall)(), child)
                    {
                        self.trouble(&error.to_string());
                        self.compare_now();
                    }
                    for (cloid, status) in std::iter::once(id)
                        .chain(request.attached_cloid)
                        .zip(statuses)
                    {
                        if let Status::Resting { oid } | Status::Filled { oid, .. } = status
                            && let Err(error) = self.bind(cloid, *oid)
                        {
                            self.trouble(&error.to_string());
                            self.compare_now();
                        }
                    }
                }
                self.in_flight -= 1;
                self.log(&match &result {
                    Ok(statuses) if statuses.is_empty() => format!("{id}: accepted"),
                    Ok(statuses) => format!("{id}: {statuses:?}"),
                    Err(error) => format!("{id}: {error}"),
                });
                let answer = outcome::read(&request, result);
                if matches!(&answer, Answer::Rejected { code, .. } if code == outcome::NO_BUILDER_FEE)
                {
                    self.approved_fee = Some(0);
                    self.next_fee = Instant::now();
                }
                self.answers.push_back((id, answer));
            }
            Done::LookedUp(id, result) => {
                if let Some(search) = self.searches.get_mut(&id) {
                    search.is_running = false;
                }
                match result {
                    Ok(lookup) => {
                        if let Err(error) = self.observe_open(&lookup.open) {
                            self.trouble(&error.to_string());
                            return;
                        }
                        if lookup.answer != Answer::Unknown {
                            self.log(&format!("{id}: looked up, {:?}", lookup.answer));
                            self.searches.remove(&id);
                            self.answers.push_back((id, lookup.answer));
                            for update in lookup.ended {
                                self.hear_ended(update);
                            }
                        }
                    }
                    Err(error) => self.trouble(&format!("cannot look {id} up: {error}")),
                }
            }
            Done::Clock(reading) => {
                self.is_reading_clock = false;
                let was_right = self.clock.is_right();
                if !self.clock.check(reading, self.began.elapsed()) {
                    self.next_reading = Instant::now() + RETRY;
                    self.trouble("Hyperliquid takes too long to tell the time");
                    return;
                }
                self.next_reading = Instant::now() + CHECK_CLOCK_EVERY;
                let is_right = self.clock.is_right();
                self.engine.trust_clock(is_right);
                if !is_right {
                    let reason = NotReady::ClockIsWrong(self.clock.ahead());
                    self.trouble(&format!("nothing is opened: {reason}"));
                } else {
                    self.trouble = None;
                    if !was_right {
                        self.log("the clock of this machine is right again");
                    }
                }
            }
            Done::NoClock(error) => {
                self.is_reading_clock = false;
                self.next_reading = Instant::now() + RETRY;
                self.trouble(&format!("cannot read Hyperliquid's clock: {error}"));
            }
            Done::Compared(result) => {
                self.comparison.is_running = false;
                match result {
                    Ok(snapshot) => self.compare_with(&snapshot),
                    Err(error) => {
                        self.comparison.next = Instant::now() + RETRY;
                        self.trouble(&format!("cannot read the account: {error}"));
                    }
                }
            }
            Done::ApprovedFee(result) => {
                self.is_reading_fee = false;
                match result {
                    Ok(fee) => {
                        self.approved_fee = Some(fee);
                        self.next_fee = Instant::now() + READ_FEE_EVERY;
                    }
                    Err(error) => {
                        self.next_fee = Instant::now() + RETRY;
                        self.trouble(&format!("cannot read the approved builder fee: {error}"));
                    }
                }
            }
            Done::Funding(asked, result) => {
                self.is_reading_funding = false;
                match result {
                    Ok(payments) => {
                        self.next_funding = Instant::now() + READ_FUNDING_EVERY;
                        self.hear_funding(asked, payments);
                    }
                    Err(error) => {
                        self.next_funding = Instant::now() + RETRY;
                        self.trouble(&format!("cannot read the funding payments: {error}"));
                    }
                }
            }
            Done::Approval(Ok(approval)) => match self.check_approval(&approval) {
                Ok(Ok(())) => {}
                // It may be approved yet, so go on.
                Ok(Err(reason)) => self.log(&format!("nothing can be sent: {reason}")),
                Err(error) => self.trouble(&error.to_string()),
            },
            Done::Approval(Err(_)) => {}
            Done::Readings(number, result) => {
                // Only the first one is ever read for, and it may be another by now.
                let first = self.wishes.front_mut();
                let Some(wish) = first.filter(|wish| wish.number == number) else {
                    return;
                };
                wish.is_reading = false;
                match *result {
                    Ok(readings) => wish.readings = Some(readings),
                    Err(error) => {
                        let line = format!("{}: {error}", describe_wish(&wish.command));
                        if let Some(wish) = self.wishes.pop_front() {
                            let _ = wish.answer.send(None);
                        }
                        self.log(&line);
                    }
                }
            }
        }
    }

    // ---- What follows from it ----

    fn turn(&mut self) {
        // Before anything is sent, and before anything takes its time.
        while let Ok(order) = self.commands.0.try_recv() {
            self.obey(order);
        }
        self.read_clock();
        let Some(now) = self.now() else {
            // Not at the very beginning.
            if self.clock.was_checked() {
                self.engine.reconnect();
                self.comparison.recovering.clear();
                self.note_stops();
                self.is_live = false;
                self.is_feed_doubtful = true;
            }
            self.decide(None);
            return;
        };
        if self.is_feed_doubtful {
            match self.listen() {
                Ok(()) => self.is_feed_doubtful = false,
                Err(error) => self.trouble(&error.to_string()),
            }
        }
        for event in std::mem::take(&mut self.unsorted) {
            self.hear(event);
        }
        self.tell_answers(now);
        // This also sets off the timers that are due. Whatever the strategies want
        // done waits for the comparison below.
        self.tell_events(now);
        self.tell_prices(now);
        self.read_fee();
        self.read_funding(now);
        self.decide(Some(now));
        let is_compared = self.comparison.is_done_once;
        if is_compared {
            match self.engine.poll(now) {
                Ok(steps) => {
                    for (id, steps) in steps {
                        self.report_steps(&id, &steps);
                    }
                }
                Err(error) => self.trouble(&error.to_string()),
            }
        }
        // An order without the builder fee cannot get it later. What reduces risk
        // does not wait for that, nor for the comparison.
        self.send(now, is_compared && self.is_fee_known());
        self.look_up();
        self.compare();
        self.note_progress(now);
        self.report_pauses();
    }

    fn read_clock(&mut self) {
        let is_known = self.now().is_some();
        // After a jump, do not wait for the next regular one.
        let is_due = Instant::now() >= self.next_reading
            || !is_known && self.next_reading > Instant::now() + RETRY;
        if self.is_reading_clock || !is_due {
            return;
        }
        self.is_reading_clock = true;
        let (exchange, wall) = (self.exchange.clone(), self.wall.clone());
        self.work.push(
            async move {
                match exchange.time().await {
                    Ok(server) => {
                        let answered = wall();
                        let took = u64::try_from(server.round_trip.as_millis());
                        Done::Clock(Reading {
                            asked: answered.saturating_sub(took.unwrap_or(u64::MAX)),
                            answered,
                            exchange: server.time,
                        })
                    }
                    Err(error) => Done::NoClock(error),
                }
            }
            .boxed_local(),
        );
    }

    /// Whether the account still has the agent. Only for the user to know: without
    /// it, Hyperliquid refuses everything anyway.
    fn read_approval(&self) {
        if self.engine.deployments().next().is_none() {
            return;
        }
        let exchange = self.exchange.clone();
        self.work
            .push(async move { Done::Approval(Approval::read(&*exchange).await) }.boxed_local());
    }

    /// Also remembers until when the agent is approved.
    fn check_approval(&mut self, approval: &Approval) -> Result<Result<(), NotReady>, Error> {
        let now = self.now().unwrap_or_else(|| (self.wall)());
        let (account, agent) = (self.exchange.account(), self.exchange.agent());
        let seen = self.engine.agent_valid_until()?;
        match approval.check(account, agent, now, seen) {
            Ok(until) => {
                if let Some(until) = until
                    && seen != Some(until)
                {
                    self.engine.set_agent_valid_until(now, until)?;
                }
                Ok(Ok(()))
            }
            Err(reason) => Ok(Err(reason)),
        }
    }

    fn tell_answers(&mut self, now: Timestamp) {
        while let Some((request, answer)) = self.answers.pop_front() {
            match self.engine.answered(now, request, answer) {
                Ok(steps) => {
                    if let Ok(Some(id)) = self.engine.deployment_of(request) {
                        self.report_steps(&id, &steps);
                    }
                }
                // The engine takes it for unanswered now, so it is looked up.
                Err(error) => self.trouble(&format!("{request}: {error}")),
            }
        }
    }

    fn tell_events(&mut self, now: Timestamp) {
        // One deployment that does not work must not hold up the others.
        let mut waiting: VecDeque<News> = VecDeque::new();
        for news in std::mem::take(&mut self.events) {
            let (id, payload) = (&news.deployment, &news.payload);
            if waiting.iter().any(|earlier| earlier.deployment == *id) {
                waiting.push_back(news);
                continue;
            }
            match self.engine.handle(id, now, payload.clone()) {
                Ok(steps) => {
                    self.trouble = None;
                    if let Some(line) = &news.line
                        && steps.iter().any(|step| step.event.payload == *payload)
                    {
                        self.say(id, line);
                    }
                    self.report_steps(id, &steps);
                }
                // It works again some time, and then this comes first.
                Err(error @ (Error::Store(_) | Error::Host(_))) => {
                    self.trouble(&error.to_string());
                    waiting.push_back(news);
                }
                Err(error) => self.say(id, &format!("ignored: {error}")),
            }
        }
        self.events = waiting;
    }

    fn tell_prices(&mut self, now: Timestamp) {
        if Instant::now() < self.next_prices {
            return;
        }
        self.next_prices = Instant::now() + TELL_PRICES_EVERY;
        for (market, price) in std::mem::take(&mut self.prices) {
            if let Err(error) = self.engine.mark_price(now, &market, price, now) {
                self.trouble(&error.to_string());
            }
        }
    }

    /// `may_open` is false while something is missing that opening writes need.
    fn send(&mut self, now: Timestamp, may_open: bool) {
        self.note_stops();
        loop {
            let next = if may_open {
                self.engine.next_request(now)
            } else {
                self.engine.next_safe_request(now)
            };
            let request = match next {
                Ok(Some(request)) => request,
                Ok(None) => return,
                Err(error) => return self.trouble(&error.to_string()),
            };
            let builder = self.builder_of(&request);
            let action = self.asset_of(&request.write).and_then(|asset| {
                action::action(
                    request.id,
                    &request.write,
                    request.attached_cloid,
                    asset,
                    builder,
                )
            });
            let action = match action {
                Ok(action) => action,
                Err(message) => {
                    self.log(&format!("{}: not sent, {message}", request.id));
                    let answer = Answer::NotSent {
                        code: "not-supported".into(),
                        message,
                    };
                    self.answers.push_back((request.id, answer));
                    continue;
                }
            };
            let expires_after = action::expires_after(&request, self.opening_lifetime);
            self.log(&format!(
                "{}: sending {}, nonce {}{}{}",
                request.id,
                describe(&request.write),
                request.nonce,
                expires_after.map_or_else(String::new, |time| format!(", expires at {time}")),
                builder.map_or_else(String::new, |builder| format!(
                    ", builder fee {} tenths of a basis point",
                    builder.fee
                )),
            ));
            self.in_flight += 1;
            let exchange = self.exchange.clone();
            let owner = self.engine.deployment_of(request.id).ok().flatten();
            let (reduces, stops) = (request.write.reduces_risk(), self.may_open.clone());
            let is_wanted =
                move || reduces || owner.as_ref().is_some_and(|id| stops.borrow().contains(id));
            self.work.push(
                async move {
                    let result = exchange
                        .send(action, request.nonce, expires_after, is_wanted)
                        .await;
                    Done::Sent(request, result)
                }
                .boxed_local(),
            );
        }
    }

    fn asset_of(&self, write: &Write) -> Result<(u32, u32), String> {
        let market = match write {
            Write::Place(order) | Write::Modify { to: order, .. } => &order.market,
            Write::Cancel { market, .. } | Write::SetLeverage { market, .. } => market,
        };
        let asset = self.assets.get(market).copied();
        asset.ok_or_else(|| format!("there is no market {market}"))
    }

    fn builder_of(&self, request: &Request) -> Option<Builder> {
        let (id, _) = self.engine.owner(request.id).ok()??;
        let tier = self.engine.deployment(&id)?.manifest().builder_fee.tier;
        builder::of_order(self.exchange.network(), tier, self.approved_fee?)
    }

    fn look_up(&mut self) {
        let unresolved = match self.engine.unresolved() {
            Ok(unresolved) => unresolved,
            Err(error) => return self.trouble(&error.to_string()),
        };
        // What Hyperliquid reported by itself in the meantime.
        self.searches.retain(|id, search| {
            search.is_running || unresolved.iter().any(|request| request.id == *id)
        });
        for request in unresolved {
            if self.answers.iter().any(|(id, _)| *id == request.id) {
                continue;
            }
            let search = self.searches.entry(request.id).or_insert(Search {
                since: Instant::now(),
                looks: 0,
                is_running: false,
            });
            if search.is_running {
                continue;
            }
            // At once the first time, and then more and more seldom.
            let wait = (Duration::from_secs(2) * search.looks).min(LONGEST_RETRY);
            search.is_running = true;
            search.looks += 1;
            if search.looks == 1 {
                let what = describe(&request.write);
                self.log(&format!("{}: looking up {what}", request.id));
            }
            let expires_after = action::expires_after(&request, self.opening_lifetime);
            let exchange = self.exchange.clone();
            self.work.push(
                async move {
                    sleep(wait).await;
                    let result = outcome::look_up(&*exchange, &request, expires_after).await;
                    Done::LookedUp(request.id, result)
                }
                .boxed_local(),
            );
        }
    }

    fn is_fee_known(&self) -> bool {
        self.approved_fee.is_some() || builder::address(self.exchange.network()).is_none()
    }

    fn read_fee(&mut self) {
        if self.is_reading_fee || Instant::now() < self.next_fee {
            return;
        }
        let Some(builder) = builder::address(self.exchange.network()) else {
            return;
        };
        self.is_reading_fee = true;
        let exchange = self.exchange.clone();
        self.work.push(
            async move { Done::ApprovedFee(exchange.max_builder_fee(builder).await) }.boxed_local(),
        );
    }

    /// The feed says nothing about funding, so this asks. It goes on after the latest
    /// payment in the ledger, which also makes up for the time the program did not run.
    fn read_funding(&mut self, now: Timestamp) {
        if self.is_reading_funding || !self.is_live || Instant::now() < self.next_funding {
            return;
        }
        let since = self
            .engine
            .deployments()
            .filter(|id| !self.paid_out.contains(*id))
            .filter_map(|id| self.engine.ledger(id))
            .filter(|ledger| {
                ledger
                    .ended_at()
                    .is_none_or(|ended| now.saturating_sub(ended) < FUNDING_AFTER_END_MS)
            })
            .map(Ledger::funding_known_until)
            .min();
        let Some(since) = since else { return };
        self.is_reading_funding = true;
        let exchange = self.exchange.clone();
        self.work.push(
            async move { Done::Funding(now, exchange.funding_since(since).await) }.boxed_local(),
        );
    }

    /// The engine ignores what it has already.
    fn hear_funding(&mut self, asked: Timestamp, payments: Vec<Funding>) {
        for payment in payments {
            let owner = self.engine.deployments().find(|id| {
                self.engine
                    .ledger(id)
                    .is_some_and(|ledger| ledger.owns_funding(&payment.market, payment.time))
            });
            let Some(id) = owner.map(str::to_owned) else {
                continue;
            };
            let line = format!(
                "funding of {} USDC on {} {}",
                payment.amount, payment.position_size, payment.market
            );
            self.events.push_back(News {
                deployment: id,
                payload: EventPayload::Funding(payment),
                line: Some(line),
            });
        }
        let engine = &self.engine;
        self.paid_out.extend(
            engine
                .deployments()
                .filter(|id| {
                    let ended = engine.ledger(id).and_then(Ledger::ended_at);
                    ended.is_some_and(|ended| ended.saturating_add(LATE_REPORTS_MS) < asked)
                })
                .map(str::to_owned),
        );
    }

    /// While everything is quiet, there is nothing to make up for.
    fn note_progress(&mut self, now: Timestamp) {
        let is_all_told = self.events.is_empty()
            && self.unsorted.is_empty()
            && self.unbound.is_empty()
            && self.engine.deployments().all(|id| {
                self.engine.ledger(id).is_none_or(|ledger| {
                    // With a known mismatch, both stay open until the user ends
                    // the deployment. That must not hold up the others: fills of
                    // the remainders are read from the time of the order.
                    is_known_to_differ(ledger)
                        || !self.engine.recovering(id)
                            && ledger.awaiting_comparison().next().is_none()
                })
            });
        if self.is_live && is_all_told && Instant::now() >= self.next_progress {
            self.next_progress = Instant::now() + NOTE_PROGRESS_EVERY;
            let until = now.saturating_sub(LATE_REPORTS_MS);
            if let Err(error) = self.engine.set_heard_until(now, until) {
                self.trouble(&error.to_string());
            }
        }
    }

    // ---- Comparing ----

    fn compare_now(&mut self) {
        let soon = Instant::now().max(self.comparison.earliest);
        self.comparison.next = self.comparison.next.min(soon);
    }

    fn compare(&mut self) {
        if self.engine.deployments().next().is_none() {
            self.comparison.is_done_once = true;
            return;
        }
        // While something is on its way, the two sides differ by it.
        let is_quiet = self.in_flight == 0
            && self
                .searches
                .values()
                .all(|search| search.since.elapsed() > LONGEST_SEARCH)
            && self.events.is_empty()
            && self.unsorted.is_empty()
            && self.answers.is_empty();
        if self.comparison.is_running || !self.is_live || !is_quiet {
            return;
        }
        let endings = match self.engine.end_checks() {
            Ok(endings) => endings,
            Err(error) => return self.trouble(&error.to_string()),
        };
        let settling = self.engine.deployments().any(|id| {
            self.engine.ledger(id).is_some_and(|ledger| {
                is_ending(ledger) && ledger.awaiting_comparison().next().is_some()
            })
        });
        if !endings.is_empty() || settling {
            self.compare_now();
        }
        if Instant::now() < self.comparison.next {
            return;
        }
        self.comparison.endings = endings;
        let remainders = match self.remainders() {
            Ok(orders) => orders,
            Err(error) => {
                self.trouble(&error.to_string());
                self.comparison.next = Instant::now() + RETRY;
                return;
            }
        };
        self.comparison.is_running = true;
        let mut markets: Vec<_> = self
            .engine
            .deployments()
            .filter_map(|id| self.engine.ledger(id))
            .flat_map(|ledger| ledger.markets())
            .filter(|(_, market)| market.confirmed_leverage().is_some())
            .map(|(name, _)| name.clone())
            .collect();
        markets.dedup();
        let known = self
            .engine
            .deployments()
            .filter_map(|id| self.engine.ledger(id))
            .flat_map(|ledger| {
                ledger
                    .sent_orders()
                    .filter(|order| order.is_placed())
                    .map(|order| (order.cloid, ledger.order_id(&order.terms.key)))
            })
            .collect();
        self.comparison.recovering = self
            .engine
            .deployments()
            .filter(|id| self.engine.recovering(id))
            .map(|id| {
                (
                    id.to_owned(),
                    self.engine.deployment(id).unwrap().end_of_log(),
                )
            })
            .collect();
        let recovery_markets = self
            .comparison
            .recovering
            .keys()
            .flat_map(|id| self.engine.envelope(id).unwrap().markets.clone())
            .collect();
        let exchange = self.exchange.clone();
        self.work.push(
            async move {
                Done::Compared(
                    Snapshot::compare(&*exchange, markets, known, remainders, recovery_markets)
                        .await,
                )
            }
            .boxed_local(),
        );
    }

    fn remainders(&mut self) -> Result<BTreeMap<u64, Timestamp>, Error> {
        let mut orders = BTreeMap::new();
        self.comparison.remainders.clear();
        for id in self.engine.deployments() {
            let Some(ledger) = self.engine.ledger(id) else {
                continue;
            };
            for key in ledger.awaiting_comparison() {
                let Some(oid) = ledger.order_id(key) else {
                    continue;
                };
                let since = self
                    .engine
                    .submitted_at(id, key)?
                    .unwrap_or(ledger.deployed_at());
                orders.insert(oid, since.saturating_sub(crate::MAX_SKEW_MS));
                self.comparison
                    .remainders
                    .entry(id.to_owned())
                    .or_default()
                    .push(key.clone());
            }
        }
        Ok(orders)
    }

    fn observe_open(
        &mut self,
        orders: &[keeper_hyperliquid_client::OpenOrder],
    ) -> Result<(), Error> {
        let now = (self.wall)();
        for open in orders {
            if let Some(cloid) = open.cloid {
                self.bind(cloid, open.order_id)?;
            }
            self.engine
                .observe_open(now, open.order_id, open.remaining_size)?;
        }
        Ok(())
    }

    fn hear_ended(&mut self, mut update: keeper_hyperliquid_client::OrderUpdate) {
        // A lookup supplies the terminal detail, not the quantity traded.
        // It may also be the first time we hear of the oid. Both lookup paths
        // supply the cloid they asked for, even if the response omitted it.
        update.remaining_size = self
            .engine
            .deployments()
            .filter_map(|id| self.engine.ledger(id))
            .flat_map(|ledger| ledger.sent_orders())
            .find(|order| Some(order.cloid) == update.cloid)
            .map(|order| order.terms.size)
            .unwrap_or_default();
        if update.status == Some(keeper_events::OrderStatus::Filled) {
            update.remaining_size = Decimal::ZERO;
        }
        self.hear(Event::OrderUpdate(update));
    }

    fn compare_with(&mut self, snapshot: &Snapshot) {
        let Some(now) = self.now() else {
            // A pause must not get into the log with a wrong time.
            self.comparison.next = Instant::now() + RETRY;
            return;
        };
        if let Err(error) = self.observe_open(&snapshot.orders) {
            self.trouble(&error.to_string());
            self.comparison.next = Instant::now() + RETRY;
            return;
        }
        if !snapshot.ended.is_empty() {
            for update in &snapshot.ended {
                self.hear_ended(update.clone());
            }
            self.comparison.next = Instant::now() + RETRY;
            return;
        }
        // A waiting stop has no oid in the submission reply. Even after the
        // answer, a fill without a cloid may be its first report. Keep the
        // replay cursor behind it until all possible owners have been bound.
        let awaiting_ids = self.engine.deployments().any(|id| {
            self.engine.ledger(id).is_some_and(|ledger| {
                ledger
                    .sent_orders()
                    .any(|order| ledger.order_id(&order.terms.key).is_none())
            })
        });
        if self.searches.is_empty() && self.in_flight == 0 && !awaiting_ids {
            self.unbound.clear();
        }
        if !self.events.is_empty() {
            self.comparison.next = Instant::now() + RETRY;
            return;
        }
        // Count even fills missed by the feed. The engine deduplicates them
        // against the log before the position is compared.
        for fill in &snapshot.fills {
            self.hear(Event::Fill(fill.clone()));
        }
        self.tell_events(now);
        if !self.events.is_empty() || !self.unsorted.is_empty() {
            self.comparison.next = Instant::now() + RETRY;
            return;
        }
        let ids: Vec<_> = self.engine.deployments().map(str::to_owned).collect();
        for id in ids {
            let Some(ledger) = self.engine.ledger(&id) else {
                continue;
            };
            if self
                .engine
                .deployment(&id)
                .is_some_and(|deployment| deployment.status() == keeper_engine::Status::Ended)
            {
                self.comparison.suspicions.remove(&id);
                continue;
            }
            let found = differences(ledger, snapshot).join("; ");
            let paused_for_difference = is_known_to_differ(ledger);
            // A hand trade can keep the positions different forever. After
            // checking the venue's fills, release only untraded remainders.
            let ending_with_difference = paused_for_difference
                && is_ending(ledger)
                && ledger
                    .last_fill_at
                    .is_none_or(|time| time <= snapshot.state.time);
            if (found.is_empty() || ending_with_difference)
                && self.unbound.is_empty()
                && let Some(keys) = self.comparison.remainders.get(&id)
                && keys.iter().all(|key| {
                    snapshot
                        .orders
                        .iter()
                        .all(|order| ledger.order_id(key) != Some(order.order_id))
                })
                && let Err(error) = self.engine.confirm_remainders(&id, now, keys)
            {
                self.trouble(&error.to_string());
                self.comparison.next = Instant::now() + RETRY;
                return;
            }
            if found.is_empty() || paused_for_difference {
                self.comparison.suspicions.remove(&id);
                continue;
            }
            let suspicion = self.comparison.suspicions.entry(id.clone()).or_default();
            if suspicion.difference != found {
                suspicion.difference.clone_from(&found);
                suspicion.same = 0;
            }
            suspicion.same += 1;
            suspicion.any += 1;
            let is_certain =
                suspicion.same >= CONFIRMATIONS || suspicion.any >= CHANGING_CONFIRMATIONS;
            let count = suspicion.any;
            self.say(&id, &format!("Hyperliquid differs ({count}): {found}"));
            if !is_certain {
                continue;
            }
            self.comparison.suspicions.remove(&id);
            let paused = self
                .engine
                .pause(&id, now, PauseReason::PositionMismatch, &found);
            if let Err(error) = paused {
                self.trouble(&format!("cannot pause: {error}"));
            }
        }
        self.confirm_endings(now, snapshot);
        let needs_comparison = self.engine.deployments().any(|id| {
            self.engine.ledger(id).is_some_and(|ledger| {
                !is_known_to_differ(ledger) && ledger.awaiting_comparison().next().is_some()
            })
        });
        let needs_recovery = self.engine.deployments().any(|id| {
            self.engine.recovering(id)
                && self
                    .engine
                    .ledger(id)
                    .is_some_and(|ledger| !is_known_to_differ(ledger))
        });
        if self.comparison.suspicions.is_empty()
            && self.unbound.is_empty()
            && !needs_comparison
            && !needs_recovery
        {
            self.comparison.next = Instant::now() + RECONCILE_EVERY;
            self.comparison.earliest = Instant::now() + RECONCILE_AT_MOST_EVERY;
            if let Some(wish) = self.wishes.front_mut() {
                wish.awaiting_comparison = false;
            }
            if !self.comparison.is_done_once {
                self.comparison.is_done_once = true;
                self.log("compared positions, orders and leverage with Hyperliquid");
            }
        } else {
            self.comparison.next = Instant::now() + RETRY;
            self.comparison.earliest = self.comparison.next;
        }
    }

    fn confirm_endings(&mut self, now: Timestamp, snapshot: &Snapshot) {
        if (self.comparison.endings.is_empty() && self.comparison.recovering.is_empty())
            || !self.is_live
        {
            return;
        }
        let positions = snapshot
            .state
            .positions
            .iter()
            .map(|position| (position.market.clone(), position.size))
            .collect();
        let orders = snapshot
            .orders
            .iter()
            .filter_map(|order| {
                let cloid = order.cloid.or_else(|| {
                    let (id, key) = self.engine.owner_by_id(order.order_id)?;
                    self.engine
                        .ledger(&id)?
                        .open_orders()
                        .find(|own| own.terms.key == key && own.terms.market == order.market)
                        .map(|own| own.cloid)
                })?;
                Some((cloid, order.remaining_size))
            })
            .collect();
        for (id, sequence) in std::mem::take(&mut self.comparison.recovering) {
            if !self.unbound.is_empty()
                || self.comparison.suspicions.contains_key(&id)
                || self
                    .engine
                    .deployment(&id)
                    .is_none_or(|deployment| deployment.end_of_log() != sequence)
                || self.engine.ledger(&id).is_none_or(|ledger| {
                    ledger
                        .last_fill_at
                        .is_some_and(|time| time > snapshot.state.time)
                        || ledger
                            .markets()
                            .values()
                            .any(|market| market.price_at() > snapshot.state.time)
                        || !differences(ledger, snapshot).is_empty()
                })
            {
                continue;
            }
            match self
                .engine
                .reconcile(&id, now, &positions, &orders, &snapshot.marks)
            {
                Ok(steps) => self.report_steps(&id, &steps),
                Err(error) => self.trouble(&error.to_string()),
            }
        }
        for check in std::mem::take(&mut self.comparison.endings) {
            let id = &check.deployment;
            if self.engine.ledger(id).is_some_and(|ledger| {
                ledger
                    .last_fill_at
                    .is_some_and(|time| time > snapshot.state.time)
            }) {
                continue;
            }
            if let Err(error) = self.engine.confirm_end(now, &check, &positions, &orders) {
                self.trouble(&error.to_string());
            }
        }
    }

    // ---- What people read ----

    fn log(&mut self, line: &str) {
        (self.report)(line);
    }

    fn say(&mut self, id: &str, line: &str) {
        (self.report)(&format!("[{id}] {line}"));
    }

    fn trouble(&mut self, line: &str) {
        if self.trouble.as_deref() != Some(line) {
            self.trouble = Some(line.to_owned());
            (self.report)(line);
        }
    }

    fn report_steps(&mut self, id: &str, steps: &[Step]) {
        for step in steps {
            if let EventPayload::IntentResult(result) = &step.event.payload
                && let IntentOutcome::Rejected(rejection) = &result.outcome
            {
                let (key, code, message) = (&result.key, &rejection.code, &rejection.message);
                self.say(id, &format!("{key} was rejected ({code}): {message}"));
            }
            match &step.outcome {
                Outcome::Failed(failure) => {
                    self.say(id, &format!("the strategy failed: {failure}"));
                }
                Outcome::Skipped => {}
                Outcome::Evaluated(intents) | Outcome::Controlled { intents, .. } => {
                    for intent in intents {
                        match intent {
                            Intent::Log(entry) => {
                                self.say(id, &format!("{:?}: {}", entry.level, entry.message));
                            }
                            Intent::Notify(note) => {
                                self.say(id, &format!("NOTICE {}: {}", note.title, note.body));
                            }
                            _ => {}
                        }
                    }
                }
            }
        }
    }

    /// Whoever pauses a deployment, it is said once.
    fn report_pauses(&mut self) {
        let ids: Vec<_> = self.engine.deployments().map(str::to_owned).collect();
        for id in ids {
            let pause = self.engine.ledger(&id).and_then(|ledger| ledger.pause());
            let Some(pause) = pause.cloned() else {
                self.reported_pauses.remove(&id);
                continue;
            };
            if self.reported_pauses.insert(id.clone(), pause.id) != Some(pause.id) {
                for cause in &pause.causes {
                    let (reason, message) = (cause.reason, &cause.message);
                    self.say(&id, &format!("PAUSED ({reason:?}): {message}"));
                }
            }
        }
    }
}

/// Has the engine do what a command says, answers, and gives a line for the log.
///
/// `known` is `None` while nobody knows what time it is. The clock of the machine
/// must not get into the log of a deployment then, but the command cannot wait.
fn carry_out(
    engine: &mut Engine,
    known: Option<Timestamp>,
    wall: Timestamp,
    command: &Command,
    answer: oneshot::Sender<Option<Verdict>>,
) -> String {
    let what = match &command.what {
        Tightening::EngageKillSwitch => "the kill switch".to_owned(),
        Tightening::Pause(id) => format!("a pause of {id}"),
        Tightening::End(id) => format!("an end of {id}"),
    };
    let now = known.unwrap_or_else(|| engine.time_for(command, wall));
    let verdict = engine.obey(now, command);
    let line = match &verdict {
        Ok(verdict) => describe_verdict(&what, verdict),
        Err(error) => format!("{what} failed: {error}"),
    };
    // Whoever asked may be gone.
    let _ = answer.send(verdict.ok());
    line
}

fn describe_wish(command: &Approved) -> String {
    match &command.what {
        Loosening::ReleaseKillSwitch => "the release of the kill switch".into(),
        Loosening::Close { deployment, .. } => format!("closing {deployment}"),
        Loosening::Start { deployment, .. } => format!("the start of {deployment}"),
        Loosening::Resume { deployment, .. } => format!("the resumption of {deployment}"),
    }
}

fn describe_verdict(what: &str, verdict: &Verdict) -> String {
    match verdict {
        Verdict::Accepted(Durability::Stored) => format!("{what} is in force"),
        Verdict::Accepted(Durability::InMemoryOnly) => {
            format!("{what} is in force, but could NOT be stored: a restart would undo it")
        }
        Verdict::Refused(refusal) => format!("{what} was refused: {refusal}"),
        Verdict::NotReady(code) => format!("{what} was refused: not ready [{code}]"),
        Verdict::Repeated(_) | Verdict::End { repeated: true, .. } => {
            format!("{what} was asked for again; nothing was done")
        }
        Verdict::End {
            repeated: false, ..
        } => format!("{what} is in force"),
    }
}

fn is_ending(ledger: &Ledger) -> bool {
    ledger
        .end_receipt()
        .is_some_and(|end| end.remaining.is_none())
}

/// Whether the deployment is paused because Hyperliquid has something else.
fn is_known_to_differ(ledger: &Ledger) -> bool {
    ledger.has_position_mismatch()
}

fn describe(write: &Write) -> String {
    match write {
        Write::Place(order) => format!(
            "{} ({:?} {} {}, {:?}{})",
            order.key,
            order.side,
            order.size,
            order.market,
            order.kind,
            if order.reduce_only {
                ", reduce-only"
            } else {
                ""
            }
        ),
        Write::Modify { to, .. } => format!("a change of {}", to.key),
        Write::Cancel { key, .. } => format!("the cancellation of {key}"),
        Write::SetLeverage { market, leverage } => {
            format!("a leverage of {leverage} for {market}, isolated")
        }
    }
}
