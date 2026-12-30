//! Commands, as they go over a channel or the local socket. The rules are in
//! `protocol/commands.md`. What a command does is up to the engine.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use keeper_engine::{Command, CommandId, Durability, Instruction, Refusal, Tightening, Verdict};
use keeper_protocol::PROTOCOL_VERSION;
use keeper_protocol::prost::Message;
use keeper_protocol::sigla::keeper::command::v1::{
    CommandAccepted, CommandRejected, CommandRejectionReason as Reason, CommandRequest,
    CommandResponse, EarlierResult, command_request::Command as Requested,
    command_response::Result as Answer,
};
use sigla_channel::{MuxError, MuxStream};
use tokio::time::timeout;

use crate::approve::{self, Signer};
use crate::session::{Desk, Peer, REQUEST_TIMEOUT};

/// The metadata of the stream that a command comes on.
pub const COMMAND_STREAM: &[u8] = b"sigla.keeper.command.v1";

/// Hands an instruction to the engine. `None` if it could not be carried out: nothing has
/// changed then. It is carried out even if nobody waits for the result any more.
pub type Obey = Arc<dyn Fn(Instruction) -> BoxFuture<'static, Option<Verdict>> + Send + Sync>;

pub async fn serve(stream: &MuxStream, desk: &Desk, peer: &Peer) -> Result<(), MuxError> {
    let Ok(request) = timeout(REQUEST_TIMEOUT, stream.recv()).await else {
        stream.reset();
        return Ok(());
    };
    let response = CommandResponse {
        protocol_version: PROTOCOL_VERSION,
        result: Some(answer(&request?.unwrap_or_default(), desk, peer).await),
    };
    stream.send(response.encode_to_vec()).await?;
    stream.close_and_flush().await;
    Ok(())
}

async fn answer(request: &[u8], desk: &Desk, peer: &Peer) -> Answer {
    let instruction = read(request).and_then(|command| instruction(command, desk, peer));
    let instruction = match instruction {
        Ok(instruction) => instruction,
        Err(rejected) => return Answer::Rejected(rejected),
    };
    match (desk.obey)(instruction).await {
        Some(Verdict::End { receipt, repeated }) => {
            let end = crate::status::end_receipt(&receipt);
            if repeated {
                Answer::Rejected(CommandRejected {
                    earlier_result: Some(EarlierResult {
                        accepted: true,
                        end: Some(Box::new(end)),
                        ..Default::default()
                    }),
                    ..rejected(Reason::DuplicateCommandId)
                })
            } else {
                Answer::Accepted(CommandAccepted {
                    durable: true,
                    end: Some(end),
                })
            }
        }
        Some(Verdict::Accepted(durability)) => Answer::Accepted(CommandAccepted {
            durable: durability == Durability::Stored,
            end: None,
        }),
        Some(Verdict::Refused(refusal)) => Answer::Rejected(rejected(reason(refusal))),
        Some(Verdict::NotReady(code)) => Answer::Rejected(CommandRejected {
            detail: code.to_owned(),
            ..rejected(Reason::NotReady)
        }),
        Some(Verdict::Repeated(earlier)) => Answer::Rejected(CommandRejected {
            earlier_result: Some(EarlierResult {
                accepted: earlier.is_ok(),
                end: None,
                reason: earlier.map_or_else(reason, |()| Reason::Unspecified).into(),
            }),
            ..rejected(Reason::DuplicateCommandId)
        }),
        None => Answer::Rejected(rejected(Reason::TemporaryFailure)),
    }
}

/// Checks 1 to 4.
fn instruction(
    command: Requested,
    desk: &Desk,
    peer: &Peer,
) -> Result<Instruction, CommandRejected> {
    // The command line cannot sign, and neither can a browser.
    let phone = match peer {
        Peer::Device(device) => desk.access.command_key(device).map(|command_key| Signer {
            device: *device,
            command_key,
        }),
        Peer::Local => None,
    };
    let keeper = desk.access.identity();
    let command = match command {
        Requested::StartDeployment(signed) => {
            return approve::start(&signed, phone.as_ref(), &keeper).map(Into::into);
        }
        Requested::ResumeDeployment(signed) => {
            return approve::resume(&signed, phone.as_ref(), &keeper).map(Into::into);
        }
        Requested::ReleaseKillSwitch(signed) => {
            return approve::release(&signed, phone.as_ref(), &keeper).map(Into::into);
        }
        Requested::CloseDeployment(signed) => {
            return approve::close(&signed, phone.as_ref(), &keeper).map(Into::into);
        }
        Requested::EndDeployment(end) => {
            id(&end.command_id)
                .zip(id(&end.deployment_id))
                .map(|(id, deployment)| Command {
                    id,
                    what: Tightening::End(hex::encode(deployment)),
                })
        }
        Requested::PauseDeployment(pause) => id(&pause.command_id)
            .zip(id(&pause.deployment_id))
            .map(|(id, deployment)| Command {
                id,
                what: Tightening::Pause(hex::encode(deployment)),
            }),
        Requested::EngageKillSwitch(engage) => id(&engage.command_id).map(|id| Command {
            id,
            what: Tightening::EngageKillSwitch,
        }),
    };
    command
        .map(Into::into)
        .ok_or_else(|| rejected(Reason::Malformed))
}

fn read(request: &[u8]) -> Result<Requested, CommandRejected> {
    let request = CommandRequest::decode(request).map_err(|_| rejected(Reason::Malformed))?;
    check_version(request.protocol_version)?;
    request.command.ok_or_else(|| rejected(Reason::Malformed))
}

pub fn check_version(version: u32) -> Result<(), CommandRejected> {
    match version {
        PROTOCOL_VERSION => Ok(()),
        // It is not set.
        0 => Err(rejected(Reason::Malformed)),
        _ => Err(CommandRejected {
            min_protocol_version: PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
            ..rejected(Reason::UnsupportedVersion)
        }),
    }
}

pub fn id(bytes: &[u8]) -> Option<CommandId> {
    bytes.try_into().ok()
}

pub fn rejected(reason: Reason) -> CommandRejected {
    CommandRejected {
        reason: reason.into(),
        ..CommandRejected::default()
    }
}

const fn reason(refusal: Refusal) -> Reason {
    match refusal {
        // It would take a signature.
        Refusal::CommandLineNotTrusted | Refusal::PhoneNotPinned => Reason::InvalidSignature,
        Refusal::Expired => Reason::Expired,
        Refusal::Superseded => Reason::Superseded,
        Refusal::KillSwitchEngaged => Reason::KillSwitchEngaged,
        Refusal::DeploymentExists => Reason::DeploymentExists,
        Refusal::UnknownDeployment => Reason::UnknownDeployment,
        Refusal::InvalidEnvelope => Reason::Malformed,
        Refusal::StrategyMismatch => Reason::StrategyMismatch,
        Refusal::ParamsMismatch => Reason::ParamsMismatch,
        Refusal::EnvelopeMismatch => Reason::EnvelopeMismatch,
        Refusal::MarketInUse => Reason::MarketInUse,
        Refusal::NotReady => Reason::NotReady,
        Refusal::WrongState => Reason::WrongState,
        Refusal::DrawdownLimit => Reason::DrawdownLimit,
        Refusal::PositionMismatch => Reason::PositionMismatch,
    }
}
