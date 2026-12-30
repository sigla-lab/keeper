//! The commands that stop something. They work at any time, also when no `keeperd`
//! runs: what they ask for is stored then, and in force from the next start on.

use std::error::Error;
use std::thread::sleep;
use std::time::{Duration, Instant};

use keeper_channel::local::{self, LocalError};
use keeper_engine::{
    Command, CommandId, Durability, Engine, Limits, Refusal, StrategyHost, Tightening, Verdict,
    clock,
};
use keeper_protocol::PROTOCOL_VERSION;
use keeper_protocol::sigla::keeper::command::v1::{
    CommandRejectionReason, CommandRequest, EndDeployment, EngageKillSwitch, PauseDeployment,
    command_request::Command as Requested, command_response::Result as Answer,
};

use crate::daemon::{Data, installation};

type Result<T, E = Box<dyn Error>> = std::result::Result<T, E>;

/// How long to go on while a `keeperd` starts, ends or does not answer.
const TRY_FOR: Duration = Duration::from_secs(60);
const RETRY: Duration = Duration::from_millis(300);

/// Pauses a deployment: cancels its orders that would open something and opens
/// nothing more.
///
/// Positions stay, and so do the orders that protect them. Only a paired phone can
/// let it go on.
#[derive(clap::Args)]
pub struct Pause {
    #[command(flatten)]
    data: Data,
    /// The id of the deployment, as `keeperd status` shows it.
    #[arg(value_parser = deployment_id)]
    deployment: String,
}

/// Engages the kill switch: pauses all deployments, cancels their orders that would open
/// something, and lets nothing through that is not reducing risk.
///
/// Positions stay, and so do the orders that protect them. Orders that were not
/// placed by Keeper are not touched. Only a paired phone can take it back, and then has to
/// resume each deployment.
#[derive(clap::Args)]
pub struct KillSwitch {
    #[command(flatten)]
    data: Data,
}

/// Ends a deployment, keeping its positions and stop losses. Requests cancellation
/// of all its other orders. Use status to see what remains once they settle.
#[derive(clap::Args)]
pub struct End {
    #[command(flatten)]
    data: Data,
    /// The id of the deployment, as `keeperd status` shows it.
    #[arg(value_parser = deployment_id)]
    deployment: String,
}

impl End {
    pub fn run(&self) -> Result<()> {
        give(&self.data, &Tightening::End(self.deployment.clone()))
    }
}

impl Pause {
    pub fn run(&self) -> Result<()> {
        // A pause of a deployment that does not exist yet is allowed, because a phone
        // may send it before the start arrives. Here it is a mistake.
        give(&self.data, &Tightening::Pause(self.deployment.clone()))
    }
}

impl KillSwitch {
    pub fn run(&self) -> Result<()> {
        give(&self.data, &Tightening::EngageKillSwitch)
    }
}

fn deployment_id(text: &str) -> Result<String, &'static str> {
    let mut id = [0; 16];
    hex::decode_to_slice(text, &mut id).map_err(|_| "an id has 32 hexadecimal digits")?;
    Ok(hex::encode(id))
}

fn give(data: &Data, what: &Tightening) -> Result<()> {
    let mut id: CommandId = [0; 16];
    getrandom::fill(&mut id)?;
    let command = Command {
        id,
        what: what.clone(),
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let deadline = Instant::now() + TRY_FOR;
    loop {
        // The same bytes every time, so that it is carried out once.
        let error = match runtime.block_on(ask(data, &command)) {
            Ok(result) => return result,
            Err(LocalError::NotRunning(_)) => match data.lock() {
                Ok(_lock) => {
                    carry_out(data, &command)?;
                    println!(
                        "No keeperd is running. Orders that are at Hyperliquid already stay \
                         there until it runs again."
                    );
                    return Ok(());
                }
                Err(error) => error,
            },
            Err(error) => error.into(),
        };
        if Instant::now() >= deadline {
            return Err(error);
        }
        sleep(RETRY);
    }
}

/// The outer error is worth another try.
async fn ask(data: &Data, command: &Command) -> Result<Result<()>, LocalError> {
    let socket = data.socket();
    let command_id = command.id.to_vec();
    let requested = match &command.what {
        Tightening::EngageKillSwitch => {
            Requested::EngageKillSwitch(EngageKillSwitch { command_id })
        }
        Tightening::Pause(id) | Tightening::End(id) => {
            let status = local::read_status(&socket).await?;
            let mut known = status.deployments.iter();
            let Some(deployment) = known.find(|known| hex::encode(&known.deployment_id) == *id)
            else {
                return Ok(Err(unknown(id)));
            };
            let deployment_id = deployment.deployment_id.clone();
            if matches!(command.what, Tightening::End(_)) {
                Requested::EndDeployment(EndDeployment {
                    command_id,
                    deployment_id,
                })
            } else {
                Requested::PauseDeployment(PauseDeployment {
                    command_id,
                    deployment_id,
                })
            }
        }
    };
    let request = CommandRequest {
        protocol_version: PROTOCOL_VERSION,
        command: Some(requested),
    };
    let rejected = match local::give_command(&socket, &request).await? {
        Answer::Accepted(accepted) => {
            let durability = if accepted.durable {
                Durability::Stored
            } else {
                Durability::InMemoryOnly
            };
            return Ok(tell(&command.what, durability));
        }
        Answer::Rejected(rejected) => rejected,
    };
    Ok(match (rejected.reason(), rejected.earlier_result) {
        // An earlier try has arrived, and only its answer got lost.
        (CommandRejectionReason::DuplicateCommandId, Some(earlier)) if earlier.accepted => {
            tell(&command.what, Durability::Stored)
        }
        (CommandRejectionReason::TemporaryFailure, _) => {
            return Err(LocalError::Unexpected(
                "it could not do it; its log says why".into(),
            ));
        }
        (CommandRejectionReason::WrongState, _) => Err(Refusal::WrongState.into()),
        (reason, _) => Err(format!("keeperd refused it: {}", reason.as_str_name()).into()),
    })
}

/// Does it without a `keeperd` that runs.
fn carry_out(data: &Data, command: &Command) -> Result<()> {
    let store = data.store()?;
    installation(&store)?;
    let mut engine = Engine::open(store)?;
    if let Tightening::Pause(id) = &command.what {
        let mut known = engine.not_loaded()?.into_iter();
        let (_, envelope) = known
            .find(|(known, _)| known == id)
            .ok_or_else(|| unknown(id))?;
        let host = StrategyHost::new(Limits::LIVE)?;
        engine.load(id, data.strategy(&host, &envelope)?)?;
    }
    let now = engine.time_for(command, clock::now());
    match engine.obey(now, command)? {
        Verdict::NotReady(code) => Err(code.into()),
        // This program ends now, and with it whatever is not stored.
        Verdict::Accepted(Durability::InMemoryOnly) => {
            Err("it could not be stored, so nothing has changed".into())
        }
        Verdict::Refused(Refusal::UnknownDeployment)
            if matches!(command.what, Tightening::End(_)) =>
        {
            let Tightening::End(id) = &command.what else {
                unreachable!()
            };
            Err(unknown(id))
        }
        Verdict::Refused(refusal) | Verdict::Repeated(Err(refusal)) => Err(refusal.into()),
        Verdict::Accepted(Durability::Stored) | Verdict::Repeated(Ok(())) | Verdict::End { .. } => {
            tell(&command.what, Durability::Stored)
        }
    }
}

fn unknown(id: &str) -> Box<dyn Error> {
    format!("there is no deployment {id}; `keeperd status` lists them").into()
}

fn tell(what: &Tightening, durability: Durability) -> Result<()> {
    match what {
        Tightening::Pause(id) => println!("The deployment {id} is paused."),
        Tightening::End(id) => {
            println!("End requested for {id}. Positions and stop losses stay.");
            println!("Use `keeperd status` to see which orders remain after cancellation.");
            return Ok(());
        }
        Tightening::EngageKillSwitch => {
            println!("The kill switch is engaged, and every deployment is paused.");
        }
    }
    println!("Positions and the orders that protect them stay. Only a paired phone can undo this.");
    match durability {
        Durability::Stored => Ok(()),
        Durability::InMemoryOnly => Err("it is in force, but keeperd could not store it: a \
                                         restart would undo it. Run this again"
            .into()),
    }
}
