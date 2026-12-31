//! Engine-owned settlement, shared by commands and strategy controls.

use super::{
    Account, CommandId, Durability, Engine, Error, Mandate, Refusal, Status, Timestamp, Verdict,
};
use crate::Hash;
use crate::gate;
use crate::ledger::{Ledger, PauseReason};
use crate::store::{Progress, WriteRecord, WriteState};
use keeper_events::{
    Decimal, Intent, IntentKey, LimitOrder, OrderKind, PlaceOrder, Side, TimeInForce,
};
use keeper_hyperliquid::Cloid;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

/// What remained at the venue when this attempt settled.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemainingOrder {
    #[serde(with = "crate::cloid::text")]
    pub cloid: Cloid,
    pub terms: PlaceOrder,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndReceipt {
    pub command: Option<CommandId>,
    pub close: bool,
    /// Absent until the venue has confirmed what remains.
    pub remaining: Option<Vec<RemainingOrder>>,
    pub error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Ending {
    pub receipt: EndReceipt,
    pub seq: u64,
    pub closing: bool,
    pub own: BTreeSet<IntentKey>,
}

impl Ending {
    pub(crate) fn new(command: Option<CommandId>, close: bool, seq: u64) -> Self {
        Self {
            receipt: EndReceipt {
                command,
                close,
                remaining: None,
                error: None,
            },
            seq,
            closing: false,
            own: BTreeSet::new(),
        }
    }
}

/// A venue read must start after the last outstanding write and report. A
/// response for an earlier attempt or an earlier ledger is discarded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EndCheck {
    pub deployment: String,
    command: Option<CommandId>,
    seq: u64,
    cursor: u64,
    closing: bool,
    read: u64,
}

impl Account {
    fn check(&self, id: &str) -> Option<EndCheck> {
        let ledger = &self.ledger;
        let end = ledger.ending.as_ref()?;
        if end.receipt.remaining.is_some()
            || self.deployment.status() != Status::Paused
            || ledger.cursor != self.deployment.end_of_log()
            || ledger.orders.values().any(|order| {
                !order.protects()
                    || !order.is_placed()
                    || !order.missing.is_zero()
                    || order.is_over()
            })
        {
            return None;
        }
        Some(EndCheck {
            deployment: id.to_owned(),
            command: end.receipt.command,
            seq: end.seq,
            cursor: ledger.cursor,
            closing: end.closing,
            read: self.close_read.as_ref().map_or(0, |(next, _)| next.read),
        })
    }

    pub(super) fn check_end(&self) -> Result<(), Error> {
        check_end(self.deployment.status(), &self.ledger)
    }
}

impl Engine {
    pub(super) fn verdict(&self, id: &CommandId, repeated: bool) -> Verdict {
        let receipt = self.accounts.values().find_map(|account| {
            let ledger = &account.ledger;
            ledger
                .previous_ends
                .iter()
                .chain(ledger.end_receipt())
                .find(|receipt| receipt.command.as_ref() == Some(id))
        });
        match receipt {
            Some(receipt) => Verdict::End {
                receipt: receipt.clone(),
                repeated,
            },
            None if repeated => Verdict::Repeated(Ok(())),
            None => Verdict::Accepted(Durability::Stored),
        }
    }

    /// What the driver must confirm from a fresh account and open-order read.
    pub fn end_checks(&self) -> Result<Vec<EndCheck>, Error> {
        let mut checks: Vec<_> = self
            .accounts
            .iter()
            .filter_map(|(id, account)| account.check(id))
            .collect();
        if !checks.is_empty() {
            let open = self.store.open_writes()?;
            checks.retain(|check| !open.iter().any(|(id, _)| id == &check.deployment));
        }
        Ok(checks)
    }

    /// Confirm that all the expected fills arrived and the remaining orders
    /// are still at the venue. No stale read can start or finish a close.
    pub fn confirm_end(
        &mut self,
        now: Timestamp,
        check: &EndCheck,
        positions: &BTreeMap<String, Decimal>,
        orders: &BTreeMap<Cloid, Decimal>,
    ) -> Result<(), Error> {
        let id = &check.deployment;
        self.refresh(id)?;
        let account = self.account(id)?;
        if account.check(id).as_ref() != Some(check) {
            return Ok(());
        }
        let mut ledger = account.ledger.clone();
        let previous = account.close_read.take();
        for cloid in orders.keys() {
            if !ledger.orders.values().any(|order| order.cloid == *cloid)
                && self.owner(*cloid)?.is_some_and(|(owner, _)| owner == *id)
            {
                // A venue order that belongs to us has not reached the ledger.
                return Ok(());
            }
        }
        let end = ledger.ending.as_ref().unwrap();
        if ledger
            .orders
            .values()
            .any(|order| orders.get(&order.cloid) != Some(&order.terms.size))
        {
            // A fill or cancellation can still be on its way.
            return Ok(());
        }
        // Only a close needs the ledger's position to size an order. After
        // a manual trade, End can still hand over the confirmed stops.
        let mismatch = end.receipt.close
            && ledger.markets.iter().any(|(market, state)| {
                state.holding.size != positions.get(market).copied().unwrap_or_default()
            });
        if mismatch
            && !ledger.pause().is_some_and(|pause| {
                pause
                    .causes
                    .iter()
                    .any(|cause| cause.reason == PauseReason::PositionMismatch)
            })
        {
            // A single stale account read can still precede a fill.
            return Ok(());
        }
        let mut step = Progress {
            sync: true,
            ..Default::default()
        };
        let has_position = ledger
            .markets
            .keys()
            .any(|market| positions.get(market).is_some_and(|size| !size.is_zero()));
        if end.receipt.close && !has_position && !ledger.orders.is_empty() {
            // Wait for the venue to remove the stops on the flat account.
            return Ok(());
        }
        let retry = end.receipt.command.is_some()
            && ledger
                .previous_ends
                .last()
                .is_some_and(|receipt| receipt.error.as_deref() == Some("position-mismatch"));
        // A strategy cannot authorize a close on a position known to have
        // changed, even if it happens to match the old size again.
        let changed = end.receipt.command.is_none()
            && ledger.pause().is_some_and(|pause| {
                pause
                    .causes
                    .iter()
                    .any(|cause| cause.reason == PauseReason::PositionMismatch)
            });
        if end.receipt.close && has_position && !end.closing && !changed && (!mismatch || retry) {
            if retry {
                let current: BTreeMap<_, _> = ledger
                    .markets
                    .keys()
                    .map(|market| {
                        (
                            market.clone(),
                            positions.get(market).copied().unwrap_or_default(),
                        )
                    })
                    .collect();
                if !previous.is_some_and(|(expected, last)| expected == *check && last == current) {
                    let next = EndCheck {
                        read: check.read + 1,
                        ..check.clone()
                    };
                    self.account(id)?.close_read = Some((next, current));
                    return Ok(());
                }
            }
            self.close_positions(id, &mut ledger, &mut step, positions)?;
        } else {
            let receipt = &mut ledger.ending.as_mut().unwrap().receipt;
            if receipt.close && has_position {
                let error = if mismatch || changed {
                    "position-mismatch"
                } else {
                    "position-remains"
                };
                receipt.error = Some(error.into());
            }
            receipt.remaining = Some(
                ledger
                    .orders
                    .values()
                    .map(|order| RemainingOrder {
                        cloid: order.cloid,
                        terms: order.terms.clone(),
                    })
                    .collect(),
            );
        }
        self.advance(id, now, ledger, &step)?;
        self.advance_end(id, now)
    }

    // The attempt and all its writes enter the store together. Once closing,
    // even a rejection or a partial fill cannot enqueue a second IOC.
    fn close_positions(
        &self,
        id: &str,
        ledger: &mut Ledger,
        step: &mut Progress,
        positions: &BTreeMap<String, Decimal>,
    ) -> Result<(), Error> {
        let account = &self.accounts[id];
        let end = ledger.ending.as_mut().unwrap();
        end.closing = true;
        let attempt = end.receipt.command.map_or_else(
            || format!("strategy {}", end.seq),
            |id| format!("command {}", hex::encode(id)),
        );
        let mut places = Vec::new();
        for (market, state) in &ledger.markets {
            let size = positions.get(market).copied().unwrap_or_default();
            if size.is_zero() {
                continue;
            }
            let Some(price) = state.price.filter(|price| *price > Decimal::ZERO) else {
                continue;
            };
            let side = if size.is_sign_positive() {
                Side::Sell
            } else {
                Side::Buy
            };
            let factor = if side == Side::Buy { 105 } else { 95 };
            let limit = price * Decimal::from(factor) / Decimal::ONE_HUNDRED;
            let Some(size_decimals) = state.size_decimals else {
                continue;
            };
            let price = floor_price(limit, size_decimals);
            if price.is_zero() {
                continue;
            }
            let name = format!("close {attempt} {market}");
            let cloid = account.tag.cloid(id, &name, 0);
            // Unlike the CLOID, a ledger key has to fit the strategy alphabet.
            // Skip any key already chosen by the strategy before it stopped.
            let mut n = 0;
            let key = loop {
                let hash = Hash::of(format!("{name} {n}").as_bytes());
                let key: IntentKey = format!("close:{}", hex::encode(&hash.as_bytes()[..24]))
                    .parse()
                    .expect("a short hex key");
                if self.store.write_of_key(id, &key)?.is_none()
                    && self.store.attached_to(id, &key)?.is_none()
                {
                    break key;
                }
                n += 1;
            };
            end.own.insert(key.clone());
            places.push((
                cloid,
                PlaceOrder {
                    key,
                    market: market.clone(),
                    side,
                    size: size.abs(),
                    reduce_only: true,
                    kind: OrderKind::Limit(LimitOrder {
                        price,
                        time_in_force: TimeInForce::Ioc,
                    }),
                    attached_stop: None,
                },
            ));
        }
        for (cloid, order) in places {
            let key = order.key.clone();
            let intent = Intent::PlaceOrder(order);
            let (state, write, rejection) = match gate::judge(
                &account.envelope,
                self.is_stopped(),
                ledger,
                cloid,
                None,
                &intent,
            ) {
                Ok(write) => (WriteState::Pending, Some(write), None),
                Err(rejection) => (WriteState::Settled, None, Some(rejection)),
            };
            step.added.push(WriteRecord {
                cloid,
                key: Some(key),
                write,
                state,
                submitted_at: None,
                nonce: None,
                rejection,
            });
        }
        Ok(())
    }

    pub(super) fn advance_end(&mut self, id: &str, now: Timestamp) -> Result<(), Error> {
        let account = self.account(id)?;
        let ledger = &account.ledger;
        let Some(end) = &ledger.ending else {
            return Ok(());
        };
        // A strategy that never had exposure can end in the event that asked
        // for it, without a venue round trip.
        if end.receipt.command.is_none()
            && end.receipt.remaining.is_none()
            && ledger.fills == 0
            && ledger.orders.is_empty()
            && ledger
                .markets
                .values()
                .all(|market| market.holding.size.is_zero())
            && !self
                .store
                .open_writes()?
                .iter()
                .any(|(owner, _)| owner == id)
        {
            let mut ledger = self.account(id)?.ledger.clone();
            ledger.ending.as_mut().unwrap().receipt.remaining = Some(Vec::new());
            self.advance(
                id,
                now,
                ledger,
                &Progress {
                    sync: true,
                    ..Default::default()
                },
            )?;
        }
        let account = self
            .accounts
            .get_mut(id)
            .ok_or(Refusal::UnknownDeployment)?;
        let receipt = &account.ledger.ending.as_ref().unwrap().receipt;
        if receipt.remaining.is_some()
            && receipt.error.is_none()
            && account.deployment.status() != Status::Ended
        {
            let stop = keeper_events::EventPayload::Stop(keeper_events::StopCause::Ended);
            account.deployment.handle(&mut self.store, now, stop)?;
            self.read_log(id, now)?;
        }
        Ok(())
    }

    pub(super) fn request_end(
        &mut self,
        id: &str,
        now: Timestamp,
        command: CommandId,
        mandate: Option<Mandate>,
    ) -> Result<(), Error> {
        if !self.accounts.contains_key(id) && mandate.is_none() {
            let (_, _, mut ledger) = self.store.ledger(id)?.ok_or(Refusal::UnknownDeployment)?;
            let record = self.store.record(id)?.ok_or(Refusal::UnknownDeployment)?;
            check_end(record.status, &ledger)?;
            let seq = self.store.last(id)?.map_or(0, |(seq, _)| seq);
            begin(&mut ledger, command, false, seq, now);
            self.store.request_end(id, now, &ledger, command, None)??;
            return Ok(());
        }
        self.refresh(id)?;
        let account = self.account(id)?;
        account.check_end()?;
        let mut ledger = account.ledger.clone();
        begin(
            &mut ledger,
            command,
            mandate.is_some(),
            account.deployment.end_of_log(),
            now,
        );
        account.stale = true;
        self.store
            .request_end(id, now, &ledger, command, mandate)??;
        let account = self.account(id)?;
        account.ledger = ledger;
        account.stale = false;
        // The request is already durable. If preparing the cancellations fails,
        // the next poll continues from the same ledger.
        drop(self.absorb(id, now));
        Ok(())
    }
}

fn check_end(status: Status, ledger: &Ledger) -> Result<(), Error> {
    if status == Status::Ended || ledger.end_receipt().is_some_and(|end| end.error.is_none()) {
        return Err(Refusal::WrongState.into());
    }
    Ok(())
}

fn begin(ledger: &mut Ledger, command: CommandId, close: bool, seq: u64, now: Timestamp) {
    if let Some(previous) = ledger.ending.take() {
        ledger.previous_ends.push(previous.receipt);
    }
    ledger.ending = Some(Ending::new(Some(command), close, seq));
    ledger.add_pause(seq, now, PauseReason::Requested, "ending".into());
    ledger.hurry_withdrawals();
}

// Perpetuals: at most five significant figures, except for integers, and at
// most six decimals less the size precision. Round down within the 5% bound.
// https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/tick-and-lot-size
fn floor_price(price: Decimal, size_decimals: u32) -> Decimal {
    let magnitude = i64::from(price.mantissa().ilog10()) - i64::from(price.scale());
    let decimals = u32::try_from((4 - magnitude).max(0))
        .unwrap_or(u32::MAX)
        .min(6_u32.saturating_sub(size_decimals));
    price.trunc_with_scale(decimals)
}
