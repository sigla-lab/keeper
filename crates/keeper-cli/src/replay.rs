use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::sync::Arc;

use keeper_engine::replay::{Input, Replay};
use keeper_engine::simulation::{Fees, SimulatedVenue, Simulation};
use keeper_engine::{
    Deployment, Engine, Envelope, Failure, Hash, Ledger, Limits, Outcome, Package, Step, Store,
    Strategy, StrategyHost, StrategyVersion,
};
use keeper_events::{Decimal, EventPayload, Intent, StartCause, Timestamp};
use serde::{Deserialize, Serialize};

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
#[derive(clap::Args)]
pub struct Arguments {
    /// Directory of the strategy package.
    package: PathBuf,
    /// File with the parameters: a JSON object. What it leaves out gets the
    /// default from the manifest.
    #[arg(long)]
    params: PathBuf,
    /// File with the events, one JSON value per line.
    #[arg(long)]
    events: PathBuf,
    /// File with the limits of the deployment: a JSON object with
    /// `allocated_usdc`, `max_leverage`, `max_open_orders` and
    /// `max_drawdown_percent`.
    #[arg(long)]
    envelope: Option<PathBuf>,
}

/// The part of an envelope that does not follow from the strategy and its
/// parameters.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnvelopeFile {
    #[serde(with = "keeper_events::decimal")]
    allocated_usdc: Decimal,
    max_leverage: u32,
    max_open_orders: u32,
    #[serde(with = "keeper_events::decimal")]
    max_drawdown_percent: Decimal,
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
}

/// Runs one line of the file after the other.
trait Runner {
    fn line(&mut self, line: &str) -> Result<Vec<Step>, Box<dyn Error>>;
    /// The final state and the ledger.
    fn end(&self) -> (&[u8], Option<&Ledger>);
}

/// Prints the intents and leaves it at that.
struct IntentsOnly {
    deployment: Deployment,
    store: Store,
    clock: Replay,
}

impl Runner for IntentsOnly {
    fn line(&mut self, line: &str) -> Result<Vec<Step>, Box<dyn Error>> {
        Ok(self
            .clock
            .line(&mut self.deployment, &mut self.store, line)?)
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
    /// `None` until the start.
    simulation: Option<Simulation>,
}

impl Runner for Simulated {
    fn line(&mut self, line: &str) -> Result<Vec<Step>, Box<dyn Error>> {
        if line.trim().is_empty() {
            return Ok(Vec::new());
        }
        let input = serde_json::from_str(line)?;
        if let Some(simulation) = &mut self.simulation {
            return Ok(simulation.input(ID, input)?);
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
        let venue = SimulatedVenue::new(start.markets.clone(), Fees::default());
        let mut engine = Engine::open(Store::in_memory()?)?;
        let mut steps = engine.start(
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
        Ok(steps)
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
    let named = |path: &PathBuf, error: &dyn Error| format!("{}: {error}", path.display());
    let read = |path: &PathBuf| fs::read_to_string(path).map_err(|error| named(path, &error));
    let package = Package::read(&arguments.package)?;
    let params = package
        .manifest
        .complete_params(&read(&arguments.params)?)?;
    let events = File::open(&arguments.events).map_err(|error| named(&arguments.events, &error))?;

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
        Some(path) => {
            let limits: EnvelopeFile =
                serde_json::from_str(&read(path)?).map_err(|error| named(path, &error))?;
            let markets = package.manifest.declared(&params)?.markets;
            Box::new(Simulated {
                envelope: Envelope {
                    strategy: StrategyVersion::of(&strategy),
                    markets: markets.into_iter().map(|entry| entry.market).collect(),
                    allocated_usdc: limits.allocated_usdc,
                    max_leverage: limits.max_leverage,
                    max_open_orders: limits.max_open_orders,
                    max_drawdown_percent: limits.max_drawdown_percent,
                    params_hash: Hash::of(params.as_bytes()),
                },
                strategy,
                params,
                simulation: None,
            })
        }
    };
    let simulated = arguments.envelope.is_some();

    let mut output = BufWriter::new(io::stdout().lock());
    let mut print = |line: &Line| -> Result<(), Box<dyn Error>> {
        serde_json::to_writer(&mut output, line)?;
        Ok(writeln!(output)?)
    };
    let mut count = 0;
    for (index, line) in BufReader::new(events).lines().enumerate() {
        let steps = line
            .map_err(Box::<dyn Error>::from)
            .and_then(|line| runner.line(&line))
            .map_err(|error| {
                let path = arguments.events.display();
                format!("{path}:{}: {error}", index + 1)
            })?;
        for Step { event, outcome } in &steps {
            count += 1;
            let (seq, time, payload) = (event.seq, event.time, &event.payload);
            // Whatever is not in the file.
            if simulated
                && matches!(
                    payload,
                    EventPayload::IntentResult(_)
                        | EventPayload::OrderUpdate(_)
                        | EventPayload::Fill(_)
                        | EventPayload::Stop(_)
                )
            {
                print(&Line::Event { seq, time, payload })?;
            }
            match outcome {
                Outcome::Evaluated(intents) => {
                    for intent in intents {
                        print(&Line::Intent { seq, time, intent })?;
                    }
                }
                Outcome::Failed(failure) => print(&Line::Failed { seq, time, failure })?,
            }
        }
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
