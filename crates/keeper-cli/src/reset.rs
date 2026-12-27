//! Makes this Keeper forget its keys, its phones and everything that was approved.
//! The order of the steps is in [`keeper_channel::reset`].

use std::error::Error;
use std::fs::File;
use std::io::{self, IsTerminal, Write};
use std::thread::sleep;
use std::time::{Duration, Instant};

use keeper_agent_key::AgentKeyStore;
use keeper_channel::local::{self, LocalError};
use keeper_channel::reset;

use crate::daemon::{Data, RELAY, say};

type Result<T, E = Box<dyn Error>> = std::result::Result<T, E>;

/// How long a `keeperd` that runs has to end.
const STOP_WITHIN: Duration = Duration::from_secs(60);
const RETRY: Duration = Duration::from_millis(300);

const WARNING: &str = "\
This stops trading and destroys every key that keeperd has on this machine, also those
for other data directories. It forgets all paired phones, and what they have approved.
The ledger stays.

Keeper cannot cancel anything at Hyperliquid afterwards. Positions and orders that are
there stay there.
";

/// Destroys all keys and forgets all phones, to begin again with `keeperd init`.
///
/// Stops a `keeperd` that runs. If it is interrupted, run it again: nothing else
/// works until it is finished.
#[derive(clap::Args)]
pub struct Arguments {
    #[command(flatten)]
    data: Data,
    /// Do not ask.
    #[arg(long)]
    yes: bool,
}

impl Arguments {
    pub fn run(&self) -> Result<()> {
        if !self.data.exists() {
            return Err("there is no Keeper in this directory".into());
        }
        if !self.yes {
            confirm()?;
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let _lock = self.stop(&runtime)?;
        let mut store = self.data.store()?;
        // Not the keys of another one because of a wrong directory.
        if store.installation()?.is_none() {
            return Err("there is nothing to reset; `keeperd init` makes new keys".into());
        }
        let keys = AgentKeyStore::new()?;
        runtime.block_on(reset(RELAY, &keys, &mut store, &say))?;
        println!("This Keeper is reset. `keeperd init` makes new keys for the same account.");
        println!("The account may still list the old agent. Nobody has its key any more.");
        Ok(())
    }

    /// Waits until no other program uses the directory.
    fn stop(&self, runtime: &tokio::runtime::Runtime) -> Result<File> {
        let deadline = Instant::now() + STOP_WITHIN;
        loop {
            let busy = match self.data.lock() {
                Ok(lock) => return Ok(lock),
                Err(error) => error,
            };
            let asked = runtime.block_on(local::begin_reset(&self.data.socket()));
            if Instant::now() >= deadline {
                return Err(match asked {
                    // It holds the lock and does not listen.
                    Ok(()) | Err(LocalError::NotRunning(_)) => busy,
                    Err(error) => format!("{error}. Stop it and run this again").into(),
                });
            }
            sleep(RETRY);
        }
    }
}

fn confirm() -> Result<()> {
    if !io::stdin().is_terminal() {
        return Err("this asks a question; run it in a terminal, or with --yes".into());
    }
    print!("{WARNING}\nType `reset` to go on: ");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    if line.trim() == "reset" {
        Ok(())
    } else {
        Err("nothing was done".into())
    }
}
