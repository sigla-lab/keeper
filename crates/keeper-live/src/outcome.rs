//! What became of a request.
//!
//! # When a request is not coming any more
//!
//! If the answer got lost, the order is looked up by its client order id, and most
//! of the time it is there. If it is not, the request may still be on its way. It is
//! only given up once Hyperliquid can no longer accept it:
//!
//! - A request that **opens** something has an `expiresAfter`. After that time, by
//!   Hyperliquid's clock, it is refused.
//! - A request that **reduces risk** has none. So its nonce is used up: Keeper sends
//!   a `noop` with the same nonce, an action that does nothing. Hyperliquid carries
//!   out one action per nonce. If it accepts the `noop`, the request has not arrived
//!   and never will. If it says that the nonce was used, the request has arrived, and
//!   looking it up once more shows what came of it. A `noop` that got lost is simply
//!   sent again.
//!
//! Then it is looked up once more, a little later, since what Hyperliquid tells can
//! be behind what it did.
//!
//! <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/exchange-endpoint#invalidate-pending-nonce-noop>
//!
//! Sending the request itself again would not be safe, not even with the same client
//! order id: Hyperliquid accepts several orders with one id. Seen on testnet, like
//! everything here that the documentation does not mention:
//!
//! - an order that was refused because it expired cannot be looked up;
//! - its nonce is used up all the same;
//! - an agent may send a `noop`.

use std::time::Duration;

use keeper_engine::{Answer, Request, Write, gate::code};
use keeper_events::{OrderStatus, Timestamp};
use keeper_hyperliquid::{Action, ExchangeError, Status};
use keeper_hyperliquid_client::{ReadError, SendError};
use tokio::time::sleep;

use crate::exchange::Exchange;

/// How far what Hyperliquid tells may be behind what it did.
const LAG_MS: u64 = 5_000;

/// The code of an order that was refused because of its builder fee.
pub const NO_BUILDER_FEE: &str = "builder-fee-not-approved";

const DUPLICATE_NONCE: &str = "Invalid nonce: duplicate nonce";

/// Reads the answer to a request.
pub fn read(result: Result<Vec<Status>, SendError>) -> Answer {
    match result {
        Ok(statuses) => match statuses.into_iter().next() {
            // Only acknowledged, like a change of the leverage.
            None => Answer::Accepted,
            Some(Status::Error(message)) => refused(message),
            Some(
                Status::Success
                | Status::Resting { .. }
                | Status::Filled { .. }
                | Status::WaitingForTrigger,
            ) => Answer::Accepted,
            Some(_) => Answer::Unknown,
        },
        // Every request has a nonce of its own, so it was this one that used it.
        Err(SendError::Refused(ExchangeError::Rejected { message }))
            if message.starts_with(DUPLICATE_NONCE) =>
        {
            Answer::Unknown
        }
        Err(SendError::Refused(ExchangeError::Rejected { message })) => refused(message),
        Err(SendError::Refused(error)) => Answer::Rejected {
            code: match error {
                ExchangeError::UnknownSigner { .. } => "agent-not-approved",
                ExchangeError::Http { status: 429, .. } => "rate-limited",
                _ => "refused",
            }
            .into(),
            message: error.to_string(),
        },
        Err(SendError::NotSent(_)) => Answer::NeverArrived,
        Err(SendError::Unknown(_)) => Answer::Unknown,
    }
}

/// Hyperliquid's own names for the reasons where it has some, which are also what
/// looking up a refused order gives. See
/// <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/error-responses>.
fn refused(message: String) -> Answer {
    const CODES: [(&str, &str); 12] = [
        ("Order could not immediately match", "iocCancelRejected"),
        ("Order must have minimum value", "minTradeNtlRejected"),
        ("Insufficient margin", "perpMarginRejected"),
        ("Price must be divisible by tick size", "tickRejected"),
        ("Reduce only order would increase", "reduceOnlyRejected"),
        ("Post only order would have", "badAloPxRejected"),
        ("Order price too far from oracle", "oracleRejected"),
        (
            "Order would cause position to exceed",
            "perpMaxPositionRejected",
        ),
        ("Order was never placed", code::ORDER_NOT_OPEN),
        ("Action already expired", "expired"),
        (BUILDER_FEE_NOT_APPROVED, NO_BUILDER_FEE),
        ("Must deposit before", "no-deposit"),
    ];
    let code = CODES
        .iter()
        .find(|(start, _)| message.starts_with(start))
        .map_or("refused", |(_, code)| code);
    Answer::Rejected {
        code: code.into(),
        message,
    }
}

/// Looks a request up. `Unknown` if it may still arrive; ask again a little later,
/// also after an error, which is for people to read.
///
/// `expires_after` is what it was sent with.
pub async fn look_up(
    exchange: &impl Exchange,
    request: &Request,
    expires_after: Option<Timestamp>,
) -> Result<Answer, String> {
    let readable = |error: ReadError| error.to_string();
    if let Some(answer) = visible(exchange, request).await.map_err(readable)? {
        return Ok(answer);
    }
    match expires_after {
        Some(at) => {
            // The time comes from the same servers, so it is as late as the rest.
            if exchange.time().await.map_err(readable)?.time <= at + LAG_MS {
                return Ok(Answer::Unknown);
            }
        }
        None => match exchange
            .send(Action::Noop, request.nonce, None, || true)
            .await
        {
            Ok(_) => return Ok(Answer::NeverArrived),
            // Also if the nonce is too old: Hyperliquid takes none from more than
            // two days ago.
            Err(SendError::Refused(ExchangeError::Rejected { message }))
                if message.starts_with("Invalid nonce")
                    && exchange.time().await.map_err(readable)?.time >= request.nonce =>
            {
                sleep(Duration::from_millis(LAG_MS)).await;
            }
            // Such as an agent that is no longer approved.
            Err(error) => return Err(format!("its nonce cannot be used up: {error}")),
        },
    }
    Ok(visible(exchange, request)
        .await
        .map_err(readable)?
        .unwrap_or(Answer::NeverArrived))
}

/// What the state of the account says about a request. `None` if nothing.
async fn visible(exchange: &impl Exchange, request: &Request) -> Result<Option<Answer>, ReadError> {
    let find = async |order| Ok(exchange.order(order).await?.map(|state| state.update));
    Ok(match &request.write {
        Write::Place(_) => find(request.id).await?.map(|update| {
            if update.status == Some(OrderStatus::Rejected) {
                Answer::Rejected {
                    message: format!("Hyperliquid refused the order: {}", update.detail),
                    code: update.detail,
                }
            } else {
                Answer::Accepted
            }
        }),
        // The one it is about. If it is gone, it does not matter who cancelled it.
        Write::Cancel { order, .. } => find(*order).await?.and_then(|update| match update.status {
            Some(OrderStatus::Canceled) => Some(Answer::Accepted),
            Some(OrderStatus::Filled | OrderStatus::Rejected) => Some(Answer::Rejected {
                code: code::ORDER_NOT_OPEN.into(),
                message: format!("the order was over: {}", update.detail),
            }),
            _ => None,
        }),
        Write::SetLeverage { market, leverage } => {
            let now = exchange.leverage(market).await?;
            (now.is_isolated && now.value == *leverage).then_some(Answer::Accepted)
        }
        // Never sent, see `action`.
        Write::Modify { .. } => None,
    })
}

const BUILDER_FEE_NOT_APPROVED: &str = "Builder fee has not been approved";
