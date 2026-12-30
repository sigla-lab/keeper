use std::error::Error;
use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::sync::Arc;

use keeper_engine::replay::{Input, Replay};
use keeper_engine::simulation::{Fees, SimulatedVenue, Simulation};
use keeper_engine::{
    Deployment, Engine, Envelope, Failure, Hash, Ledger, Limits, Origin, Outcome, Package, Step,
    Store, Strategy, StrategyHost,
};
use keeper_events::{EventPayload, Intent, StartCause, Timestamp};
use serde::Serialize;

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
    /// `None` until the start.
    simulation: Option<Simulation>,
}

impl Runner for Simulated {
    fn line(&mut self, line: &str) -> Result<Batch, Box<dyn Error>> {
        if line.trim().is_empty() {
            return Ok(Batch::default());
        }
        let input = serde_json::from_str(line)?;
        if let Some(simulation) = &mut self.simulation {
            return Ok(Batch {
                generated_funding: matches!(input, Input::FundingRate { .. }),
                steps: simulation.input(ID, input)?,
            });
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
        Ok(Batch {
            steps,
            ..Batch::default()
        })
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
        Some(path) => Box::new(Simulated {
            envelope: read_envelope(path, &strategy, &params)?,
            strategy,
            params,
            simulation: None,
        }),
    };
    let simulated = arguments.envelope.is_some();

    let mut output = BufWriter::new(io::stdout().lock());
    let mut print = |line: &Line| -> Result<(), Box<dyn Error>> {
        serde_json::to_writer(&mut output, line)?;
        Ok(writeln!(output)?)
    };
    let mut count = 0;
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
