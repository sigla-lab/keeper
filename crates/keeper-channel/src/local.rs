//! The socket through which the command line talks to the program that runs.
//!
//! It speaks what a device speaks, without the encryption: only the user who runs
//! Keeper can open it.

use std::fmt;
use std::fs::{self, Permissions};
use std::io;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;

use keeper_protocol::PROTOCOL_VERSION;
use keeper_protocol::prost::Message;
use keeper_protocol::sigla::keeper::command::v1::{
    CommandRequest, CommandResponse, command_response,
};
use keeper_protocol::sigla::keeper::local::v1::{
    AnswerPairing, InviteOpened, OpenInvite, PairingClaimed, PairingCommand, PairingEnded,
    PairingEvent, PairingOutcome, ResetOutcome, ResetRequest, ResetResponse,
    pairing_command::Command, pairing_event::Event,
};
use keeper_protocol::sigla::keeper::status::v1::{
    StatusSnapshot, StatusSubscribeRequest, StatusUpdate, status_update::Update,
};
use sigla_channel::{
    MuxError, MuxSession, MuxStream, SessionOptions, SessionRole, StreamOptions, StreamPriority,
};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc::{Sender, channel};
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::{Instant, sleep, timeout, timeout_at};

use crate::access::{Access, NoInvitation, Question};
use crate::commands::COMMAND_STREAM;
use crate::invite::{CLAIM_WITHIN, End};
use crate::session::{self, Desk, Peer, REQUEST_TIMEOUT, STATUS_STREAM};

/// The metadata of the stream on which the command line pairs a phone.
pub const LOCAL_PAIRING_STREAM: &[u8] = b"sigla.keeper.local.pairing.v1";

/// The metadata of the stream on which the command line begins a reset.
pub const LOCAL_RESET_STREAM: &[u8] = b"sigla.keeper.local.reset.v1";

const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
/// Stopping something waits for the disk, and that was seen to take 10 seconds.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);

/// The end of the socket that answers.
pub struct Socket {
    listener: UnixListener,
    /// Whoever runs this program.
    owner: u32,
}

impl Socket {
    /// Replaces a socket that an earlier run has left behind. The caller makes sure
    /// that none is in use, and that nobody else can write to the directory.
    pub fn bind(path: &Path) -> io::Result<Self> {
        match fs::remove_file(path) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
            _ => {}
        }
        let listener = UnixListener::bind(path)?;
        fs::set_permissions(path, Permissions::from_mode(0o600))?;
        let owner = fs::symlink_metadata(path)?.uid();
        Ok(Self { listener, owner })
    }

    /// Answers until the command line begins a reset. Then the program has to end, so
    /// that nothing uses the keys any more.
    pub async fn serve(self, desk: Desk) {
        let mut sessions = JoinSet::new();
        let (on_reset, mut reset) = channel(1);
        loop {
            tokio::select! {
                Some(()) = reset.recv() => return,
                Some(_) = sessions.join_next() => {}
                accepted = self.listener.accept() => {
                    let Ok((stream, _)) = accepted else {
                        // Most likely too many open files. That passes.
                        sleep(Duration::from_secs(1)).await;
                        continue;
                    };
                    // Again, because it could be opened before its permissions were
                    // set.
                    if stream.peer_cred().is_ok_and(|peer| peer.uid() == self.owner) {
                        let (desk, on_reset) = (desk.clone(), on_reset.clone());
                        sessions.spawn(async move {
                            let role = SessionRole::Responder;
                            let options = session::options();
                            if let Ok(session) = MuxSession::open_local_unix(stream, role, options) {
                                session::serve(&session, &Peer::Local, &desk, Some(&on_reset)).await;
                            }
                        });
                    }
                }
            }
        }
    }
}

#[derive(Debug)]
pub enum LocalError {
    /// Nobody answers on the socket.
    NotRunning(io::Error),
    /// The program that runs is of another version, or something is wrong with it.
    Unexpected(String),
}

impl fmt::Display for LocalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotRunning(error) => write!(f, "no keeperd is running there: {error}"),
            Self::Unexpected(what) => write!(f, "keeperd gave no useful answer: {what}"),
        }
    }
}

impl std::error::Error for LocalError {}

fn unexpected(error: &dyn fmt::Display) -> LocalError {
    LocalError::Unexpected(error.to_string())
}

async fn open(path: &Path, metadata: &[u8]) -> Result<(MuxSession, MuxStream), LocalError> {
    let stream = UnixStream::connect(path)
        .await
        .map_err(LocalError::NotRunning)?;
    let role = SessionRole::Initiator;
    let session = MuxSession::open_local_unix(stream, role, SessionOptions::default())
        .map_err(|error| unexpected(&error))?;
    let options = StreamOptions::new(StreamPriority::Metadata).with_metadata(metadata.to_vec());
    let stream = session
        .open_stream(&options)
        .map_err(|error| unexpected(&error))?;
    Ok((session, stream))
}

/// One request and the first answer to it.
async fn ask<T: Message + Default>(
    path: &Path,
    metadata: &[u8],
    request: &impl Message,
    within: Duration,
) -> Result<T, LocalError> {
    let (_session, stream) = open(path, metadata).await?;
    let exchange = async {
        stream.send(request.encode_to_vec()).await?;
        stream.recv().await
    };
    let answer = timeout(within, exchange)
        .await
        .map_err(|error| unexpected(&error))?
        .map_err(|error| unexpected(&error))?
        .ok_or_else(|| unexpected(&"it hung up"))?;
    T::decode(&*answer).map_err(|error| unexpected(&error))
}

/// Asks the program that runs for its status.
pub async fn read_status(path: &Path) -> Result<StatusSnapshot, LocalError> {
    let request = StatusSubscribeRequest {
        protocol_version: PROTOCOL_VERSION,
        resume_from: None,
    };
    let update: StatusUpdate = ask(path, STATUS_STREAM, &request, ANSWER_TIMEOUT).await?;
    match update.update {
        Some(Update::Snapshot(snapshot)) if update.protocol_version == PROTOCOL_VERSION => {
            Ok(snapshot)
        }
        _ => Err(unexpected(&"it is of another version")),
    }
}

/// Gives a command to the program that runs. After an error, it may have been carried
/// out all the same, and the same request may be sent again.
pub async fn give_command(
    path: &Path,
    request: &CommandRequest,
) -> Result<command_response::Result, LocalError> {
    let answer: CommandResponse = ask(path, COMMAND_STREAM, request, COMMAND_TIMEOUT).await?;
    answer
        .result
        .filter(|_| answer.protocol_version == PROTOCOL_VERSION)
        .ok_or_else(|| unexpected(&"it is of another version"))
}

/// Has the program that runs begin a reset and end. After that, only finishing the
/// reset is possible.
pub async fn begin_reset(path: &Path) -> Result<(), LocalError> {
    let request = ResetRequest {
        protocol_version: PROTOCOL_VERSION,
    };
    let answer: ResetResponse = ask(path, LOCAL_RESET_STREAM, &request, COMMAND_TIMEOUT).await?;
    match answer.outcome() {
        ResetOutcome::Stopping => Ok(()),
        ResetOutcome::Failed => Err(unexpected(&"it cannot begin a reset; its log says why")),
        ResetOutcome::UnsupportedVersion | ResetOutcome::Unspecified => {
            Err(unexpected(&"it is of another version"))
        }
    }
}

/// The other end of [`begin_reset`].
pub async fn serve_reset(
    stream: &MuxStream,
    access: &Access,
    on_reset: Option<Sender<()>>,
) -> Result<(), MuxError> {
    let request = match timeout(REQUEST_TIMEOUT, stream.recv()).await {
        Ok(request) => ResetRequest::decode(&*request?.unwrap_or_default()).ok(),
        Err(_) => None,
    };
    let is_known = request.is_some_and(|request| request.protocol_version == PROTOCOL_VERSION);
    let (told, was_told) = oneshot::channel::<()>();
    let outcome = if is_known {
        let access = access.clone();
        let (begun, has_begun) = oneshot::channel();
        // Once it is written down the program has to end, also if the command line is
        // gone by then and this with it.
        tokio::spawn(async move {
            if let Err(error) = access.begin_reset().await {
                access.log(&format!("cannot begin a reset: {error}"));
                return;
            }
            let _ = begun.send(());
            let _ = timeout(ANSWER_TIMEOUT, was_told).await;
            if let Some(on_reset) = on_reset {
                let _ = on_reset.send(()).await;
            }
        });
        match has_begun.await {
            Ok(()) => ResetOutcome::Stopping,
            Err(_) => ResetOutcome::Failed,
        }
    } else {
        ResetOutcome::UnsupportedVersion
    };
    let answer = ResetResponse {
        protocol_version: PROTOCOL_VERSION,
        outcome: outcome.into(),
    };
    stream.send(answer.encode_to_vec()).await?;
    stream.close_and_flush().await;
    let _ = told.send(());
    Ok(())
}

/// The command line's end of a pairing. When it is dropped, the code is withdrawn.
pub struct Pairing {
    session: MuxSession,
    stream: MuxStream,
}

impl Pairing {
    /// Asks the program that runs for a pairing code. The first event is the code or
    /// why there is none.
    pub async fn open(path: &Path) -> Result<Self, LocalError> {
        let (session, stream) = open(path, LOCAL_PAIRING_STREAM).await?;
        let pairing = Self { session, stream };
        pairing.send(Command::Open(OpenInvite {})).await?;
        Ok(pairing)
    }

    /// Waits for what happens next. Can be dropped without losing it.
    pub async fn next(&self) -> Result<Event, LocalError> {
        let event = self.stream.recv().await;
        let event = event
            .map_err(|error| unexpected(&error))?
            .ok_or_else(|| unexpected(&"it hung up"))?;
        let event = PairingEvent::decode(&*event).map_err(|error| unexpected(&error))?;
        event
            .event
            .filter(|_| event.protocol_version == PROTOCOL_VERSION)
            .ok_or_else(|| unexpected(&"it is of another version"))
    }

    /// Tells whether both numbers are the same.
    pub async fn answer(&self, confirmed: bool) -> Result<(), LocalError> {
        self.send(Command::Answer(AnswerPairing { confirmed }))
            .await
    }

    async fn send(&self, command: Command) -> Result<(), LocalError> {
        let command = PairingCommand {
            protocol_version: PROTOCOL_VERSION,
            command: Some(command),
        };
        let sent = self.stream.send(command.encode_to_vec()).await;
        sent.map_err(|error| unexpected(&error))
    }
}

impl Drop for Pairing {
    fn drop(&mut self) {
        self.session.close("the command line is done");
    }
}

/// The other end of [`Pairing`].
pub async fn serve_pairing(stream: &MuxStream, access: &Access) -> Result<(), MuxError> {
    let outcome = pair(stream, access).await?;
    let ended = PairingEnded {
        outcome: outcome.into(),
    };
    tell(stream, Event::Ended(ended)).await?;
    stream.close_and_flush().await;
    Ok(())
}

async fn pair(stream: &MuxStream, access: &Access) -> Result<PairingOutcome, MuxError> {
    match timeout(REQUEST_TIMEOUT, command(stream)).await {
        Ok(Ok(Some(Command::Open(_)))) => {}
        Ok(Ok(_)) => return Ok(PairingOutcome::UnsupportedVersion),
        Ok(Err(error)) => return Err(error),
        Err(_) => return Err(MuxError::StreamReset),
    }
    let invitation = match access.invite() {
        Ok(invitation) => invitation,
        Err(NoInvitation::AlreadyPaired) => return Ok(PairingOutcome::AlreadyPaired),
        Err(NoInvitation::Failed(_)) => return Ok(PairingOutcome::Failed),
    };
    let opened = InviteOpened {
        code_text: invitation.code_text().to_owned(),
        claim_within_ms: milliseconds(CLAIM_WITHIN),
    };
    tell(stream, Event::Opened(opened)).await?;
    // Nothing is expected before the question, so anything that comes ends it, and
    // so does the end of the command line.
    let claimed = tokio::select! {
        claimed = invitation.claimed() => claimed,
        early = command(stream) => {
            early?;
            return Ok(PairingOutcome::Declined);
        }
    };
    let Question {
        label,
        verification_code,
        confirm_until,
    } = match claimed {
        Ok(question) => question,
        Err(end) => return Ok(outcome(end)),
    };
    let question = PairingClaimed {
        device_label: label,
        verification_code,
        confirm_within_ms: milliseconds(confirm_until - Instant::now()),
    };
    tell(stream, Event::Claimed(question)).await?;
    let is_same = tokio::select! {
        answer = timeout_at(confirm_until, command(stream)) => match answer {
            Ok(answer) => {
                matches!(answer?, Some(Command::Answer(AnswerPairing { confirmed: true })))
            }
            Err(_) => false,
        },
        // Another code was opened.
        end = invitation.ended() => return Ok(outcome(end)),
    };
    let finished = tokio::select! {
        finished = invitation.answer(is_same) => finished,
        () = stream.cancelled() => return Err(MuxError::StreamReset),
    };
    Ok(match finished {
        Ok(()) => PairingOutcome::Paired,
        Err(end) => outcome(end),
    })
}

/// `None` if it makes no sense, or if the other end is done.
async fn command(stream: &MuxStream) -> Result<Option<Command>, MuxError> {
    let command = stream.recv().await?.unwrap_or_default();
    let command = PairingCommand::decode(&*command).unwrap_or_default();
    Ok(command
        .command
        .filter(|_| command.protocol_version == PROTOCOL_VERSION))
}

async fn tell(stream: &MuxStream, event: Event) -> Result<(), MuxError> {
    let event = PairingEvent {
        protocol_version: PROTOCOL_VERSION,
        event: Some(event),
    };
    stream.send(event.encode_to_vec()).await
}

fn outcome(end: End) -> PairingOutcome {
    match end {
        End::Paired => PairingOutcome::Paired,
        End::Expired => PairingOutcome::Expired,
        End::Declined => PairingOutcome::Declined,
        End::Replaced => PairingOutcome::Replaced,
    }
}

fn milliseconds(duration: Duration) -> u32 {
    duration.as_millis().try_into().unwrap_or(u32::MAX)
}
