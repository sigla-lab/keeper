use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use keeper_engine::replay::{Input, Replay};
use keeper_engine::simulation::{Fees, SimulatedVenue, Simulation};
use keeper_engine::{
    Deployment, Engine, Envelope, Failure, Hash, Ledger, Limits, Origin, Outcome, Package,
    PauseCause, Step, Store, Strategy, StrategyHost,
};
use keeper_events::{
    Decimal, EventPayload, Intent, IntentKey, MarketInfo, OrderKind, OrderStatus, StartCause,
    Timestamp, TriggerDirection, decimal,
};
use serde::{Deserialize, Serialize};
use serde_json::value::RawValue;

use crate::envelope::{named, read, read_envelope};

/// The id of the only deployment.
const ID: &str = "replay";

/// Runs a strategy over a file of events and prints what it wants to do.
///
/// Nothing is sent anywhere. The output is one JSON value per line: an `intent`
/// for everything the strategy wants, a `failed` for every event it failed on,
/// and an `end` with the hash of its final state.
///
/// With `--envelope`, the intents go through the risk gate and to a simulated
/// exchange, which fills orders from the candles. The file then has only the
/// start, market data and funding. Every answer, fill and stop is printed as an
/// `event`, and the end comes with the ledger.
///
/// With `--summary`, only one line is printed: what a backtest reports. The same
/// input gives the same bytes on every system.
#[derive(clap::Args)]
pub struct Arguments {
    /// Directory of the strategy package.
    package: PathBuf,
    /// File with the parameters: a JSON object. What it leaves out gets the
    /// default from the manifest.
    #[arg(long)]
    params: PathBuf,
    /// File with the events, one JSON value per line. `-` is the standard input.
    #[arg(long)]
    events: PathBuf,
    /// File with the limits of the deployment: a JSON object with
    /// `allocated_usdc`, `max_leverage`, `max_open_orders` and
    /// `max_drawdown_percent`.
    #[arg(long)]
    envelope: Option<PathBuf>,
    /// File with what the simulated exchange charges and demands: a JSON object
    /// with `maker_rate` and `taker_rate`, both with the builder fee, and
    /// `margin_tiers`, by market a list of `[lower notional, maximum leverage]`.
    /// Without it, the rates are those of the lowest volume without a builder
    /// fee, and each market has a single tier.
    #[arg(long, requires = "envelope")]
    venue: Option<PathBuf>,
    /// Print only the outcome.
    #[arg(long, requires = "envelope")]
    summary: bool,
}

/// The file of `--venue`.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Terms {
    #[serde(with = "decimal")]
    maker_rate: Decimal,
    #[serde(with = "decimal")]
    taker_rate: Decimal,
    #[serde(default)]
    margin_tiers: BTreeMap<String, Vec<MarginTier>>,
}

#[derive(Deserialize)]
struct MarginTier(#[serde(with = "decimal")] Decimal, u32);

impl Terms {
    fn read(path: &Path) -> Result<Self, Box<dyn Error>> {
        let terms: Self =
            serde_json::from_str(&read(path)?).map_err(|error| named(path, &error))?;
        if [terms.maker_rate, terms.taker_rate]
            .iter()
            .any(|rate| rate.abs() >= Decimal::ONE)
        {
            return Err(format!("{}: a rate is a fraction below one", path.display()).into());
        }
        Ok(terms)
    }

    fn venue(&self, markets: Vec<MarketInfo>) -> Result<SimulatedVenue, Box<dyn Error>> {
        let fees = Fees {
            maker: self.maker_rate,
            taker: self.taker_rate,
        };
        let mut venue = SimulatedVenue::new(markets, fees).with_exact_fees();
        for (market, tiers) in &self.margin_tiers {
            let tiers: Vec<_> = tiers.iter().map(|tier| (tier.0, tier.1)).collect();
            venue
                .set_margin_tiers(market, &tiers)
                .map_err(|error| format!("{market}: {error}"))?;
        }
        Ok(venue)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
enum Line<'a> {
    Intent {
        seq: u64,
        time: Timestamp,
        intent: &'a Intent,
    },
    Event {
        seq: u64,
        time: Timestamp,
        payload: &'a EventPayload,
    },
    Failed {
        seq: u64,
        time: Timestamp,
        failure: &'a Failure,
    },
    End {
        events: u64,
        state_sha256: Hash,
        #[serde(skip_serializing_if = "Option::is_none")]
        ledger: Option<&'a Ledger>,
    },
    Summary(Box<Summary<'a>>),
}

/// What a backtest reports. Holds nothing that differs between two runs, such as
/// the random name of a pause.
#[derive(Serialize)]
struct Summary<'a> {
    events: u64,
    state_sha256: Hash,
    /// Time of the last event.
    until: Timestamp,
    /// Set if the deployment ended before that.
    ended_at: Option<Timestamp>,
    /// Why it is paused at the end, the latest last. Empty while it runs.
    paused: Vec<&'a PauseCause>,
    /// Evaluations that failed.
    failures: u64,
    /// The equity at the end less the allocation. Fees, funding and the open
    /// position at the latest price are in it.
    #[serde(with = "decimal")]
    total_pnl: Decimal,
    #[serde(with = "decimal")]
    fees: Decimal,
    /// Positive if more was received than paid.
    #[serde(with = "decimal")]
    funding: Decimal,
    #[serde(with = "decimal")]
    max_drawdown_usdc: Decimal,
    #[serde(with = "decimal")]
    max_drawdown_percent: Decimal,
    fills: u64,
    #[serde(with = "decimal")]
    traded: Decimal,
    stop_loss_triggered: bool,
    liquidated: bool,
    /// The last view of the strategy, as it is.
    view: Option<&'a RawValue>,
}

/// The largest fall of the equity from its peak, looked at after every line of
/// the file. Within a candle the order of the prices is unknown.
#[derive(Default)]
struct Drawdown {
    peak: Decimal,
    usdc: Decimal,
    percent: Decimal,
}

impl Drawdown {
    fn follow(&mut self, equity: Decimal) {
        self.peak = self.peak.max(equity);
        let fall = self.peak - equity;
        self.usdc = self.usdc.max(fall);
        // An allocation is positive, and so is the peak.
        if let Some(percent) = (fall * Decimal::ONE_HUNDRED).checked_div(self.peak) {
            self.percent = self.percent.max(percent);
        }
    }
}

#[derive(Default)]
struct Batch {
    steps: Vec<Step>,
    generated_funding: bool,
}

/// Runs one line of the file after the other.
trait Runner {
    fn line(&mut self, line: &str) -> Result<Batch, Box<dyn Error>>;
    /// The final state and the ledger.
    fn end(&self) -> (&[u8], Option<&Ledger>);
    /// What only a simulation knows.
    fn simulated(&self) -> Option<&Simulated> {
        None
    }
}

/// Prints the intents and leaves it at that.
struct IntentsOnly {
    deployment: Deployment,
    store: Store,
    clock: Replay,
}

impl Runner for IntentsOnly {
    fn line(&mut self, line: &str) -> Result<Batch, Box<dyn Error>> {
        Ok(Batch {
            steps: self
                .clock
                .line(&mut self.deployment, &mut self.store, line)?,
            ..Batch::default()
        })
    }

    fn end(&self) -> (&[u8], Option<&Ledger>) {
        (self.deployment.state(), None)
    }
}

/// Carries the intents out on a simulated exchange.
struct Simulated {
    strategy: Arc<Strategy>,
    params: String,
    envelope: Envelope,
    terms: Option<Terms>,
    drawdown: Drawdown,
    /// `None` until the start.
    simulation: Option<Simulation>,
}

impl Simulated {
    fn follow_equity(&mut self) {
        let ledger = self
            .simulation
            .as_ref()
            .and_then(|simulation| simulation.engine.ledger(ID));
        if let Some(ledger) = ledger {
            self.drawdown
                .follow(ledger.equity(self.envelope.allocated_usdc));
        }
    }

    fn summary(
        &self,
        events: u64,
        failures: u64,
        triggered: &BTreeSet<IntentKey>,
    ) -> Result<Summary<'_>, Box<dyn Error>> {
        let simulation = self.simulation.as_ref().ok_or("the file is empty")?;
        let deployment = simulation.engine.deployment(ID);
        let ledger = simulation.engine.ledger(ID).ok_or("nothing was started")?;
        let allocated = self.envelope.allocated_usdc;
        // A stop attached to an entry arrives as part of it.
        let stop_loss_triggered = simulation
            .venue
            .arrived()
            .iter()
            .flat_map(|(_, order)| [Some(order.clone()), order.attached_order()])
            .flatten()
            .any(|order| {
                matches!(&order.kind, OrderKind::Trigger(trigger)
                    if trigger.direction == TriggerDirection::StopLoss)
                    && triggered.contains(&order.key)
            });
        Ok(Summary {
            events,
            state_sha256: Hash::of(deployment.map_or(&[][..], Deployment::state)),
            until: simulation.now(),
            ended_at: ledger.ended_at(),
            paused: ledger
                .pause()
                .map_or_else(Vec::new, |pause| pause.causes.iter().collect()),
            failures,
            total_pnl: ledger.equity(allocated) - allocated,
            fees: ledger.fees,
            funding: ledger.funding,
            max_drawdown_usdc: self.drawdown.usdc,
            max_drawdown_percent: self.drawdown.percent.round_dp(12),
            fills: ledger.fills,
            traded: ledger.traded,
            stop_loss_triggered,
            liquidated: ledger.liquidations > 0,
            view: deployment
                .and_then(Deployment::view)
                .map(serde_json::from_str)
                .transpose()?,
        })
    }
}

impl Runner for Simulated {
    fn line(&mut self, line: &str) -> Result<Batch, Box<dyn Error>> {
        if line.trim().is_empty() {
            return Ok(Batch::default());
        }
        let input = serde_json::from_str(line)?;
        if let Some(simulation) = &mut self.simulation {
            let batch = Batch {
                generated_funding: matches!(input, Input::FundingRate { .. }),
                steps: simulation.input(ID, input)?,
            };
            self.follow_equity();
            return Ok(batch);
        }
        let Input::Event {
            time,
            payload: EventPayload::Start(start),
        } = input
        else {
            return Err("the file has to begin with a start".into());
        };
        if start.cause != StartCause::Deployed || !start.positions.is_empty() {
            return Err("a simulation begins with a new deployment without positions".into());
        }
        let venue = match &self.terms {
            None => SimulatedVenue::new(start.markets.clone(), Fees::default()),
            Some(terms) => terms.venue(start.markets.clone())?,
        };
        self.drawdown.peak = self.envelope.allocated_usdc;
        let mut engine = Engine::open(Store::in_memory()?)?;
        let mut steps = engine.start(
            Origin::CommandLine,
            ID,
            time,
            self.strategy.clone(),
            self.envelope.clone(),
            &self.params,
            start.markets,
            start.positions,
        )?;
        let simulation = self.simulation.insert(Simulation::new(engine, venue, time));
        steps.extend(simulation.exchange()?);
        self.follow_equity();
        Ok(Batch {
            steps,
            ..Batch::default()
        })
    }

    fn simulated(&self) -> Option<&Simulated> {
        Some(self)
    }

    fn end(&self) -> (&[u8], Option<&Ledger>) {
        let engine = self
            .simulation
            .as_ref()
            .map(|simulation| &simulation.engine);
        let state = engine
            .and_then(|engine| engine.deployment(ID))
            .map_or(&[][..], Deployment::state);
        (state, engine.and_then(|engine| engine.ledger(ID)))
    }
}

pub fn run(arguments: &Arguments) -> Result<(), Box<dyn Error>> {
    let package = Package::read(&arguments.package)?;
    let params = package
        .manifest
        .complete_params(&read(&arguments.params)?)?;
    let events: Box<dyn Read> = if arguments.events == Path::new("-") {
        Box::new(io::stdin().lock())
    } else {
        Box::new(File::open(&arguments.events).map_err(|error| named(&arguments.events, &error))?)
    };

    let strategy = Arc::new(StrategyHost::new(Limits::LIVE)?.compile(&package)?);
    let mut runner: Box<dyn Runner> = match &arguments.envelope {
        None => {
            let mut store = Store::in_memory()?;
            Box::new(IntentsOnly {
                deployment: Deployment::create(&mut store, ID, strategy, &params)?,
                store,
                clock: Replay::default(),
            })
        }
        Some(path) => Box::new(Simulated {
            envelope: read_envelope(path, &strategy, &params)?,
            strategy,
            params,
            terms: arguments.venue.as_deref().map(Terms::read).transpose()?,
            drawdown: Drawdown::default(),
            simulation: None,
        }),
    };
    let simulated = arguments.envelope.is_some();

    let mut output = BufWriter::new(io::stdout().lock());
    let mut print = |line: &Line| -> Result<(), Box<dyn Error>> {
        if arguments.summary && !matches!(line, Line::Summary(_)) {
            return Ok(());
        }
        serde_json::to_writer(&mut output, line)?;
        Ok(writeln!(output)?)
    };
    let mut count = 0;
    let mut failures = 0;
    let mut triggered = BTreeSet::new();
    for (index, line) in BufReader::new(events).lines().enumerate() {
        let batch = line
            .map_err(Box::<dyn Error>::from)
            .and_then(|line| runner.line(&line))
            .map_err(|error| {
                let path = arguments.events.display();
                format!("{path}:{}: {error}", index + 1)
            })?;
        for Step { event, outcome } in &batch.steps {
            count += 1;
            let (seq, time, payload) = (event.seq, event.time, &event.payload);
            if let EventPayload::OrderUpdate(update) = payload
                && update.status == OrderStatus::Triggered
            {
                triggered.insert(update.order.clone());
            }
            // Whatever is not in the file.
            if simulated
                && (matches!(
                    payload,
                    EventPayload::IntentResult(_)
                        | EventPayload::OrderUpdate(_)
                        | EventPayload::Fill(_)
                        | EventPayload::Stop(_)
                        | EventPayload::Liquidation(_)
                ) || batch.generated_funding && matches!(payload, EventPayload::Funding(_)))
            {
                print(&Line::Event { seq, time, payload })?;
            }
            match outcome {
                Outcome::Skipped => {}
                Outcome::Evaluated(intents) | Outcome::Controlled { intents, .. } => {
                    for intent in intents {
                        print(&Line::Intent { seq, time, intent })?;
                    }
                }
                Outcome::Failed(failure) => {
                    failures += 1;
                    print(&Line::Failed { seq, time, failure })?;
                }
            }
        }
    }
    if arguments.summary
        && let Some(simulated) = runner.simulated()
    {
        let summary = simulated.summary(count, failures, &triggered)?;
        print(&Line::Summary(Box::new(summary)))?;
    }
    let (state, ledger) = runner.end();
    print(&Line::End {
        events: count,
        state_sha256: Hash::of(state),
        ledger,
    })?;
    output.flush()?;
    Ok(())
}
