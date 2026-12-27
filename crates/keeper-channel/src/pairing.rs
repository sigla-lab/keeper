//! Pairing, as it goes over a channel. The rules are in `protocol/pairing.md`, the
//! decisions in [`crate::access`].

use std::convert::Infallible;
use std::time::Duration;

use keeper_engine::DeviceKey;
use keeper_protocol::PROTOCOL_VERSION;
use keeper_protocol::prost::Message;
use keeper_protocol::sigla::keeper::pairing::v1::{
    PairingPending, PairingRejected, PairingRejectionReason as Reason, PairingRequest,
    PairingResponse, pairing_response::Result as Answer,
};
use sigla_channel::{MuxError, MuxSession, MuxStream};
use tokio::select;
use tokio::time::timeout;

use crate::access::{Access, Requested, Stranger};
use crate::invite::rejected;
use crate::relay::{Link, Log};
use crate::session::REQUEST_TIMEOUT;

/// The metadata of the stream that a phone pairs on.
pub const PAIRING_STREAM: &[u8] = b"sigla.keeper.pairing.v1";

/// How long the phone has to hang up after the last answer. Keeper does not do so
/// first, because the answer could get lost with the channel.
const LINGER: Duration = Duration::from_secs(10);

/// Serves a device that is not pinned: one stream, one request. Tells how it ended.
pub async fn serve_stranger(
    session: &MuxSession,
    access: &Access,
    device: &DeviceKey,
    link: &Link,
    log: &Log,
) -> String {
    let stranger = access.enter();
    select! {
        () = stranger.evicted() => "another connection has taken its place".into(),
        end = exchange(session, &stranger, device, link, log) => end,
    }
}

async fn exchange(
    session: &MuxSession,
    stranger: &Stranger,
    device: &DeviceKey,
    link: &Link,
    log: &Log,
) -> String {
    let request = async {
        let stream = session.accept_stream().await?;
        if stream.options().metadata != PAIRING_STREAM {
            return None;
        }
        let request = stream.recv().await.ok()??;
        Some((stream, PairingRequest::decode(&*request).ok()?))
    };
    let Ok(Some((stream, request))) = timeout(REQUEST_TIMEOUT, request).await else {
        return "the device is not paired with this Keeper and did not ask to be".into();
    };
    let answered = async {
        let mut answer = answer(&stream, stranger, device, &request, link, log).await?;
        // A phone that is pinned would forget this Keeper after a no.
        if let Answer::Rejected(_) = answer
            && let Some(accepted) = stranger.pinned_after_all(device, &request).await
        {
            answer = Answer::Accepted(accepted);
        }
        let told = match &answer {
            Answer::Accepted(_) => "it was paired".into(),
            Answer::Rejected(rejected) => {
                format!("it was not paired: {}", rejected.reason().as_str_name())
            }
            Answer::Pending(_) => String::new(),
        };
        send(&stream, answer).await?;
        stream.close_and_flush().await;
        let _ = timeout(LINGER, session.closed()).await;
        Ok::<_, MuxError>(told)
    };
    select! {
        // A phone that has got its answer may do what it likes.
        biased;
        result = answered => result.unwrap_or_else(|error| error.to_string()),
        () = something_else(session, &stream) => "it did what only a paired device may do".into(),
        error = session.closed() => error.to_string(),
    }
}

/// Everything from the check of the request to the last answer.
async fn answer(
    stream: &MuxStream,
    stranger: &Stranger,
    device: &DeviceKey,
    request: &PairingRequest,
    link: &Link,
    log: &Log,
) -> Result<Answer, MuxError> {
    let (claims, confirm_within) = match stranger.request(device, request) {
        Ok(Requested::Accepted(accepted)) => return Ok(Answer::Accepted(accepted)),
        Ok(Requested::Claimed(claims, within)) => (claims, within),
        Err(rejected) => return Ok(Answer::Rejected(rejected)),
    };
    if let Some(within) = confirm_within {
        log.line("a phone has claimed the pairing code");
        let confirm_within_ms = within.as_millis().try_into().unwrap_or(u32::MAX);
        send(
            stream,
            Answer::Pending(PairingPending { confirm_within_ms }),
        )
        .await?;
    }
    let pinned = async {
        stranger.confirmed().await?;
        // It gives no trust, so it comes first: if it fails, nothing is pinned.
        let Some(generation) = link.establish().await else {
            log.line("the relay did not link the phone; it can try again");
            return Err(rejected(Reason::TemporaryFailure));
        };
        stranger
            .pin(device, claims, generation)
            .await
            .map_err(|error| {
                log.line(&format!("cannot pin the phone: {error}"));
                rejected(Reason::TemporaryFailure)
            })
    };
    let result: Result<_, PairingRejected> = pinned.await;
    Ok(match result {
        Ok(accepted) => {
            log.line("a phone was paired");
            Answer::Accepted(accepted)
        }
        Err(rejected) => Answer::Rejected(rejected),
    })
}

/// Answers a pinned device that has not seen the end of its pairing.
pub async fn serve_again(
    stream: &MuxStream,
    access: &Access,
    device: &DeviceKey,
) -> Result<(), MuxError> {
    let request = timeout(REQUEST_TIMEOUT, stream.recv()).await;
    let request = match request {
        Ok(request) => PairingRequest::decode(&*request?.unwrap_or_default()).ok(),
        Err(_) => None,
    };
    let Some(answer) = request.and_then(|request| access.repeat(device, &request)) else {
        stream.reset();
        return Ok(());
    };
    let answer = match answer {
        Ok(accepted) => Answer::Accepted(accepted),
        Err(rejected) => Answer::Rejected(rejected),
    };
    send(stream, answer).await?;
    stream.close_and_flush().await;
    Ok(())
}

/// Waits until the device does more than a stranger may: another stream, another
/// message, or giving up on the stream.
async fn something_else(session: &MuxSession, stream: &MuxStream) {
    let message = async {
        // The device may close its half. That is all it may do.
        if let Ok(None) = stream.recv().await {
            std::future::pending::<Infallible>().await;
        }
    };
    let other = async {
        if session.accept_stream().await.is_none() {
            // The session is over, and that says more.
            std::future::pending::<Infallible>().await;
        }
    };
    select! {
        () = message => {}
        () = other => {}
    }
}

async fn send(stream: &MuxStream, answer: Answer) -> Result<(), MuxError> {
    let response = PairingResponse {
        protocol_version: PROTOCOL_VERSION,
        result: Some(answer),
    };
    stream.send(response.encode_to_vec()).await
}
