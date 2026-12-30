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
use keeper_hyperliquid_client::{OpenOrder, OrderUpdate, ReadError, SendError};
use tokio::time::sleep;

use crate::exchange::Exchange;

/// How far what Hyperliquid tells may be behind what it did.
const LAG_MS: u64 = 5_000;

/// The code of an order that was refused because of its builder fee.
pub const NO_BUILDER_FEE: &str = "builder-fee-not-approved";

const DUPLICATE_NONCE: &str = "Invalid nonce: duplicate nonce";

/// Reads the answer to a request.
pub fn read(request: &Request, result: Result<Vec<Status>, SendError>) -> Answer {
    match result {
        Ok(statuses) if request.attached_cloid.is_some() => match statuses.as_slice() {
            [Status::Resting { .. }, Status::WaitingForFill]
            | [Status::Filled { .. }, Status::WaitingForTrigger] => Answer::Accepted,
            [Status::Error(message), Status::Error(_)] => refused(message.clone()),
            _ => Answer::Unknown,
        },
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

/// Evidence from a lookup. The book establishes membership and size. A status
/// lookup can tell us why an order ended, but can lag behind the book.
pub struct Lookup {
    pub answer: Answer,
    pub open: Vec<OpenOrder>,
    pub ended: Vec<OrderUpdate>,
}

impl Lookup {
    const fn new(answer: Answer) -> Self {
        Self {
            answer,
            open: Vec::new(),
            ended: Vec::new(),
        }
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
) -> Result<Lookup, String> {
    let readable = |error: ReadError| error.to_string();
    if let Some(lookup) = visible(exchange, request).await.map_err(readable)? {
        return Ok(lookup);
    }
    match expires_after {
        Some(at) => {
            // The time comes from the same servers, so it is as late as the rest.
            if exchange.time().await.map_err(readable)?.time <= at + LAG_MS {
                return Ok(Lookup::new(Answer::Unknown));
            }
        }
        None => match exchange
            .send(Action::Noop, request.nonce, None, || true)
            .await
        {
            Ok(_) => return Ok(Lookup::new(Answer::NeverArrived)),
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
        .unwrap_or_else(|| Lookup::new(Answer::NeverArrived)))
}

/// What the state of the account says about a request. `None` if nothing.
async fn visible(exchange: &impl Exchange, request: &Request) -> Result<Option<Lookup>, ReadError> {
    if matches!(request.write, Write::Place(_)) {
        return placed(exchange, request).await;
    }
    let find = async |order| Ok(exchange.order(order).await?.map(|state| state.update));
    Ok(match &request.write {
        Write::Place(_) => unreachable!(),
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
    }
    .map(Lookup::new))
}

/// Only a complete absence can lead to NeverArrived. A parent and its stop may
/// appear at different times, and an already filled parent has left the book.
async fn placed(exchange: &impl Exchange, request: &Request) -> Result<Option<Lookup>, ReadError> {
    let book = exchange.open_orders().await?;
    let mut lookup = Lookup::new(Answer::Accepted);
    let mut missing = false;
    for cloid in std::iter::once(request.id).chain(request.attached_cloid) {
        let state = exchange.order(cloid).await?;
        if let Some(open) = book.iter().find(|open| open.cloid == Some(cloid)) {
            lookup.open.push(open.clone());
        } else if let Some(mut update) = state.map(|state| state.update) {
            update.cloid = Some(cloid);
            if update.status.is_some_and(OrderStatus::is_final) {
                if cloid == request.id && update.status == Some(OrderStatus::Rejected) {
                    lookup.answer = Answer::Rejected {
                        message: format!("Hyperliquid refused the order: {}", update.detail),
                        code: update.detail.clone(),
                    };
                }
                lookup.ended.push(update);
            } else {
                // A stale open status alone is not evidence of membership.
                missing = true;
                lookup.answer = Answer::Unknown;
            }
        } else {
            missing = true;
        }
    }
    if missing {
        if lookup.open.is_empty() && lookup.ended.is_empty() && lookup.answer != Answer::Unknown {
            return Ok(None);
        }
        if lookup.answer == Answer::Accepted {
            lookup.answer = Answer::Unknown;
        }
    }
    Ok(Some(lookup))
}

const BUILDER_FEE_NOT_APPROVED: &str = "Builder fee has not been approved";
