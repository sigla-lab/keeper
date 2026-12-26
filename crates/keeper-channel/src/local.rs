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
use keeper_protocol::sigla::keeper::status::v1::{
    StatusSnapshot, StatusSubscribeRequest, StatusUpdate, status_update::Update,
};
use sigla_channel::{MuxSession, SessionOptions, SessionRole, StreamOptions, StreamPriority};
use tokio::net::{UnixListener, UnixStream};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

use crate::feed::StatusFeed;
use crate::session::{self, STATUS_STREAM};

const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);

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

    /// Answers until it is dropped.
    pub async fn serve(self, feed: StatusFeed) {
        let mut sessions = JoinSet::new();
        loop {
            tokio::select! {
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
                        let feed = feed.clone();
                        sessions.spawn(async move {
                            let role = SessionRole::Responder;
                            let options = session::options();
                            if let Ok(session) = MuxSession::open_local_unix(stream, role, options) {
                                session::serve(&session, &feed).await;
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

/// Asks the program that runs for its status.
pub async fn read_status(path: &Path) -> Result<StatusSnapshot, LocalError> {
    let stream = UnixStream::connect(path)
        .await
        .map_err(LocalError::NotRunning)?;
    let unexpected = |error: &dyn fmt::Display| LocalError::Unexpected(error.to_string());
    let exchange = async {
        let role = SessionRole::Initiator;
        let session = MuxSession::open_local_unix(stream, role, SessionOptions::default())?;
        let options =
            StreamOptions::new(StreamPriority::Metadata).with_metadata(STATUS_STREAM.to_vec());
        let stream = session.open_stream(&options)?;
        let request = StatusSubscribeRequest {
            protocol_version: PROTOCOL_VERSION,
            resume_from: None,
        };
        stream.send(request.encode_to_vec()).await?;
        stream.recv().await
    };
    let answer = timeout(ANSWER_TIMEOUT, exchange)
        .await
        .map_err(|error| unexpected(&error))?
        .map_err(|error| unexpected(&error))?
        .ok_or_else(|| unexpected(&"it hung up"))?;
    let update = StatusUpdate::decode(&*answer).map_err(|error| unexpected(&error))?;
    match update.update {
        Some(Update::Snapshot(snapshot)) if update.protocol_version == PROTOCOL_VERSION => {
            Ok(snapshot)
        }
        _ => Err(unexpected(&"it is of another version")),
    }
}
