use std::error::Error;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::PathBuf;
use std::sync::Arc;

use keeper_engine::replay::Replay;
use keeper_engine::{
    Deployment, Failure, Hash, Limits, Outcome, Package, Step, Store, StrategyHost,
};
use keeper_events::{Intent, Timestamp};
use serde::Serialize;

/// Runs a strategy over a file of events and prints what it wants to do.
///
/// Nothing is sent anywhere. The output is one JSON value per line: an `intent`
/// for everything the strategy wants, a `failed` for every event it failed on,
/// and an `end` with the hash of its final state.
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
}

#[derive(Serialize)]
#[serde(rename_all = "kebab-case")]
enum Line<'a> {
    Intent {
        seq: u64,
        time: Timestamp,
        intent: &'a Intent,
    },
    Failed {
        seq: u64,
        time: Timestamp,
        failure: &'a Failure,
    },
    End {
        events: u64,
        state_sha256: Hash,
    },
}

pub fn run(arguments: &Arguments) -> Result<(), Box<dyn Error>> {
    let named = |path: &PathBuf, error: &dyn Error| format!("{}: {error}", path.display());
    let package = Package::read(&arguments.package)?;
    let params =
        fs::read_to_string(&arguments.params).map_err(|error| named(&arguments.params, &error))?;
    let params = package.manifest.complete_params(&params)?;
    let events = File::open(&arguments.events).map_err(|error| named(&arguments.events, &error))?;

    let strategy = StrategyHost::new(Limits::LIVE)?.compile(&package)?;
    let mut store = Store::in_memory()?;
    let mut deployment = Deployment::create(&mut store, "replay", Arc::new(strategy), &params)?;

    let mut output = BufWriter::new(io::stdout().lock());
    let mut print = |line: &Line| -> Result<(), Box<dyn Error>> {
        serde_json::to_writer(&mut output, line)?;
        Ok(writeln!(output)?)
    };
    let mut clock = Replay::default();
    let mut count = 0;
    for (index, line) in BufReader::new(events).lines().enumerate() {
        let steps = line
            .map_err(Box::<dyn Error>::from)
            .and_then(|line| Ok(clock.line(&mut deployment, &mut store, &line)?))
            .map_err(|error| {
                let path = arguments.events.display();
                format!("{path}:{}: {error}", index + 1)
            })?;
        for Step { event, outcome } in &steps {
            count += 1;
            let (seq, time) = (event.seq, event.time);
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
    print(&Line::End {
        events: count,
        state_sha256: Hash::of(deployment.state()),
    })?;
    output.flush()?;
    Ok(())
}
