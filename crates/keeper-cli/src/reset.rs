//! Makes this Keeper forget its keys, its phones and everything that was approved.
//! The order of the steps is in [`keeper_channel::reset`].

use std::error::Error;
use std::fs::File;
use std::io::{self, BufRead, IsTerminal, Write};
use std::thread::sleep;
use std::time::{Duration, Instant};

use keeper_agent_key::AgentKeyStore;
use keeper_channel::local::{self, LocalError};
use keeper_channel::reset;
use keeper_engine::{Engine, Limits, StrategyHost, clock};
use keeper_hyperliquid_client::{Client, Config, ReadError};
use keeper_live::{Holdings, Hyperliquid, withdraw};
use tokio::time::timeout;

use crate::daemon::{Data, RELAY, say};

type Result<T, E = Box<dyn Error>> = std::result::Result<T, E>;

/// How long a `keeperd` that runs has to end.
const STOP_WITHIN: Duration = Duration::from_secs(60);
/// How long to ask Hyperliquid what is left.
const LOOK_FOR: Duration = Duration::from_secs(10);
const RETRY: Duration = Duration::from_millis(300);

const WARNING: &str = "\
A reset engages the kill switch and tries for up to 30 seconds to cancel the orders in
this list that open a position. It goes on even if that fails. Positions and orders that
only reduce them stay at Hyperliquid. From then on Keeper looks after none of it, and
only you can close or cancel what is left.

It destroys every key that keeperd has on this machine, also those for other data
directories. It forgets all paired phones, and what they have approved. The ledger stays.
";

/// Destroys all keys and forgets all phones, to begin again with `keeperd init`.
///
/// Stops a `keeperd` that runs, and cancels Keeper's orders that would open something
/// if Hyperliquid answers within 30 seconds. Shows first what Keeper has there. If it
/// is interrupted, run it again: nothing else works until it is finished.
#[derive(clap::Args)]
pub struct Arguments {
    #[command(flatten)]
    data: Data,
    /// Do not ask, only show.
    #[arg(long)]
    yes: bool,
}

impl Arguments {
    pub fn run(&self) -> Result<()> {
        if !self.data.exists() {
            return Err("there is no Keeper in this directory".into());
        }
        // Until the user has agreed, this only reads.
        let books = self.data.store()?.books()?;
        println!("As far as Keeper knows, it has at Hyperliquid:\n");
        println!("{}", Holdings::remembered(&books));
        if !self.yes {
            if !io::stdin().is_terminal() {
                return Err("this asks a question; run it in a terminal, or with --yes".into());
            }
            confirm(&mut io::stdin().lock())?;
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
        runtime.block_on(reset(
            RELAY,
            &keys,
            &mut store,
            wind_down(&self.data, &keys),
            &say,
        ))?;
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

/// Cancels what would open something, and lists what is left at Hyperliquid. Whatever
/// goes wrong here, the reset goes on.
async fn wind_down(data: &Data, keys: &AgentKeyStore) {
    match cancel(data, keys).await {
        Ok(true) => say("all orders that open a position have ended"),
        Ok(false) => say("not all orders that open a position could be cancelled in time"),
        Err(error) => say(&format!("could not cancel the orders: {error}")),
    }
    let left = match left(data).await {
        Ok(left) => left,
        Err(error) => return say(&format!("cannot tell what is left: {error}")),
    };
    println!("\nLeft at Hyperliquid, and no longer looked after by Keeper:\n\n{left}");
    if !left.is_confirmed && !left.is_empty() {
        println!("Hyperliquid did not answer, so this is only what Keeper remembers.\n");
    }
}

async fn cancel(data: &Data, keys: &AgentKeyStore) -> Result<bool> {
    let store = data.store()?;
    let installation = store.installation()?.ok_or("there is no account")?;
    let mut engine = Engine::open(store)?;
    // First of all, and also if the rest cannot be done.
    let _ = engine.engage_kill_switch(clock::now());
    let host = StrategyHost::new(Limits::LIVE)?;
    for (id, envelope) in engine.not_loaded()? {
        engine.load(&id, data.strategy(&host, &envelope)?)?;
    }
    let signer = keys.open(installation.agent, installation.network)?;
    let client = Client::new(&Config::new(installation.network))?;
    let exchange = Hyperliquid::new(client, installation.account, signer);
    Ok(withdraw(engine, exchange, Box::new(say)).await?)
}

/// Takes no key, so it also works if that is missing.
async fn left(data: &Data) -> Result<Holdings> {
    let store = data.store()?;
    let books = store.books()?;
    let installation = store.installation()?.ok_or("there is no account")?;
    let client = Client::new(&Config::new(installation.network))?;
    let account = installation.account;
    let reported = timeout(LOOK_FOR, async {
        let orders = client.open_orders(account).await?;
        Ok::<_, ReadError>((orders, client.account_state(account).await?))
    });
    let reported = reported.await.ok().and_then(std::result::Result::ok);
    let reported = reported
        .as_ref()
        .map(|(orders, state)| (&orders[..], state));
    Ok(Holdings::left(&books, reported))
}

fn confirm(answer: &mut impl BufRead) -> Result<()> {
    print!("{WARNING}\nType `reset` to go on: ");
    io::stdout().flush()?;
    let mut line = String::new();
    answer.read_line(&mut line)?;
    if line.trim() == "reset" {
        Ok(())
    } else {
        Err("nothing was done".into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_word_itself_is_a_yes() {
        assert!(confirm(&mut &b"reset\n"[..]).is_ok());
        for no in ["", "\n", "y\n", "yes\n", "resett\n", "no reset\n"] {
            assert!(confirm(&mut no.as_bytes()).is_err(), "{no:?}");
        }
    }
}
