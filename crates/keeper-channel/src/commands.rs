//! Commands, as they go over a channel or the local socket. The rules are in
//! `protocol/commands.md`. What a command does is up to the engine.

use std::sync::Arc;

use futures_util::future::BoxFuture;
use keeper_engine::{Command, CommandId, Durability, Refusal, Tightening, Verdict};
use keeper_protocol::PROTOCOL_VERSION;
use keeper_protocol::prost::Message;
use keeper_protocol::sigla::keeper::command::v1::{
    CommandAccepted, CommandRejected, CommandRejectionReason as Reason, CommandRequest,
    CommandResponse, EarlierResult, command_request::Command as Requested,
    command_response::Result as Answer,
};
use sigla_channel::{MuxError, MuxStream};
use tokio::time::timeout;

use crate::session::{Desk, Peer, REQUEST_TIMEOUT};

/// The metadata of the stream that a command comes on.
pub const COMMAND_STREAM: &[u8] = b"sigla.keeper.command.v1";

/// Hands a command to the engine. `None` if it could not be carried out: nothing has
/// changed then. It is carried out even if nobody waits for the result any more.
pub type Obey = Arc<dyn Fn(Command) -> BoxFuture<'static, Option<Verdict>> + Send + Sync>;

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
    let command = match read(request) {
        Ok(command) => command,
        Err(rejected) => return Answer::Rejected(rejected),
    };
    let command = match command {
        Requested::StartDeployment(_)
        | Requested::ResumeDeployment(_)
        | Requested::ReleaseKillSwitch(_) => {
            // The command line cannot sign, and neither can a browser. For a phone,
            // this version cannot check the signature yet.
            let is_phone = matches!(peer, Peer::Device(device) if desk.access.is_phone(device));
            return Answer::Rejected(rejected(if is_phone {
                Reason::TemporaryFailure
            } else {
                Reason::InvalidSignature
            }));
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
    let Some(command) = command else {
        return Answer::Rejected(rejected(Reason::Malformed));
    };
    match (desk.obey)(command).await {
        Some(Verdict::Accepted(durability)) => Answer::Accepted(CommandAccepted {
            durable: durability == Durability::Stored,
        }),
        Some(Verdict::Refused(refusal)) => Answer::Rejected(rejected(reason(refusal))),
        Some(Verdict::Repeated(earlier)) => Answer::Rejected(CommandRejected {
            earlier_result: Some(EarlierResult {
                accepted: earlier.is_ok(),
                reason: earlier.map_or_else(reason, |()| Reason::Unspecified).into(),
            }),
            ..rejected(Reason::DuplicateCommandId)
        }),
        None => Answer::Rejected(rejected(Reason::TemporaryFailure)),
    }
}

fn read(request: &[u8]) -> Result<Requested, CommandRejected> {
    let request = CommandRequest::decode(request).map_err(|_| rejected(Reason::Malformed))?;
    match request.protocol_version {
        PROTOCOL_VERSION => request.command.ok_or_else(|| rejected(Reason::Malformed)),
        // It is not set.
        0 => Err(rejected(Reason::Malformed)),
        _ => Err(CommandRejected {
            min_protocol_version: PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
            ..rejected(Reason::UnsupportedVersion)
        }),
    }
}

fn id(bytes: &[u8]) -> Option<CommandId> {
    bytes.try_into().ok()
}

fn rejected(reason: Reason) -> CommandRejected {
    CommandRejected {
        reason: reason.into(),
        ..CommandRejected::default()
    }
}

const fn reason(refusal: Refusal) -> Reason {
    match refusal {
        // It would take a signature.
        Refusal::CommandLineNotTrusted => Reason::InvalidSignature,
        Refusal::Superseded => Reason::Superseded,
        Refusal::KillSwitchEngaged => Reason::KillSwitchEngaged,
        Refusal::DeploymentExists => Reason::DeploymentExists,
        Refusal::UnknownDeployment => Reason::UnknownDeployment,
        Refusal::InvalidEnvelope => Reason::Malformed,
        Refusal::StrategyMismatch => Reason::StrategyMismatch,
        Refusal::ParamsMismatch => Reason::ParamsMismatch,
        Refusal::MarketInUse => Reason::MarketInUse,
        Refusal::WrongState => Reason::WrongState,
        Refusal::DrawdownLimit => Reason::DrawdownLimit,
        Refusal::PositionMismatch => Reason::PositionMismatch,
    }
}
