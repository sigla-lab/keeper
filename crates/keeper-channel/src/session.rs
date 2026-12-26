//! What a device can do once it is in the channel.

use std::time::Duration;

use keeper_protocol::PROTOCOL_VERSION;
use keeper_protocol::prost::Message;
use keeper_protocol::sigla::keeper::status::v1::{
    StatusRefusalReason, StatusRefused, StatusSubscribeRequest, StatusUpdate, status_update::Update,
};
use sigla_channel::{MuxError, MuxSession, MuxStream, SessionOptions};
use tokio::select;
use tokio::task::JoinSet;
use tokio::time::timeout;

use crate::feed::StatusFeed;

/// The metadata of a stream that follows the status.
pub const STATUS_STREAM: &[u8] = b"sigla.keeper.status.v1";

/// Longer than any request there is.
const MAX_REQUEST: usize = 1_024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

pub fn options() -> SessionOptions {
    SessionOptions {
        max_incoming_message_bytes: Some(std::sync::Arc::new(|_| MAX_REQUEST)),
        ..SessionOptions::default()
    }
}

/// Serves a device until its session ends, and tells why it did. Whether it may be
/// here has been decided before.
pub async fn serve(session: &MuxSession, feed: &StatusFeed) -> MuxError {
    // Dropped with this, and then they stop.
    let mut streams = JoinSet::new();
    loop {
        select! {
            stream = session.accept_stream() => match stream {
                Some(stream) if stream.options().metadata == STATUS_STREAM => {
                    let feed = feed.clone();
                    streams.spawn(async move {
                        // It fails when the device is gone.
                        let _ = follow_status(&stream, &feed).await;
                    });
                }
                Some(unknown) => unknown.reset(),
                None => return session.closed().await,
            },
            Some(_) = streams.join_next() => {}
        }
    }
}

async fn follow_status(stream: &MuxStream, feed: &StatusFeed) -> Result<(), MuxError> {
    let Ok(request) = timeout(REQUEST_TIMEOUT, stream.recv()).await else {
        stream.reset();
        return Ok(());
    };
    let request = match read_request(&request?.unwrap_or_default()) {
        Ok(request) => request,
        Err(refused) => {
            let answer = StatusUpdate {
                protocol_version: PROTOCOL_VERSION,
                cursor: None,
                update: Some(Update::Refused(refused)),
            };
            stream.send(answer.encode_to_vec()).await?;
            stream.close_and_flush().await;
            return Ok(());
        }
    };
    let mut subscription = feed.subscribe(request.resume_from);
    loop {
        select! {
            () = stream.cancelled() => return Ok(()),
            update = subscription.next() => stream.send(update.encode_to_vec()).await?,
        }
    }
}

fn read_request(bytes: &[u8]) -> Result<StatusSubscribeRequest, StatusRefused> {
    let malformed = StatusRefused {
        reason: StatusRefusalReason::Malformed.into(),
        ..StatusRefused::default()
    };
    match StatusSubscribeRequest::decode(bytes) {
        Ok(request) if request.protocol_version == PROTOCOL_VERSION => Ok(request),
        // Version 0 means that it is not set.
        Ok(request) if request.protocol_version != 0 => Err(StatusRefused {
            reason: StatusRefusalReason::UnsupportedVersion.into(),
            min_protocol_version: PROTOCOL_VERSION,
            max_protocol_version: PROTOCOL_VERSION,
        }),
        _ => Err(malformed),
    }
}
