//! What the engine knows, as the message that devices get.

use std::collections::BTreeMap;
use std::fmt;

use keeper_engine::{Engine, Envelope, Hash, Ledger, PauseReason, Status, StrategyVersion};
use keeper_events::{Decimal, Timestamp, decimal};
use keeper_protocol::sigla::keeper::command::v1 as command;
use keeper_protocol::sigla::keeper::status::v1::{
    self as proto, DeploymentState, DeploymentStatus, KillSwitchStatus, LedgerPosition,
    LedgerSummary, StatusChange, StatusSnapshot, status_change::Change,
};

/// Decimals an average price is given with. It is a quotient, so it may have no end.
const PRICE_DECIMALS: u32 = 10;

#[derive(Debug)]
pub enum StatusError {
    Engine(keeper_engine::Error),
    /// The id of a deployment is not 16 bytes in hex.
    DeploymentId(String),
}

impl fmt::Display for StatusError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Engine(error) => error.fmt(f),
            Self::DeploymentId(id) => write!(f, "{id:?} is no id that devices can be told"),
        }
    }
}

impl std::error::Error for StatusError {}

impl From<keeper_engine::Error> for StatusError {
    fn from(error: keeper_engine::Error) -> Self {
        Self::Engine(error)
    }
}

/// The whole status at `now`.
///
/// Lists the strategies that are [installed](Engine::install).
pub fn of_engine(engine: &Engine, now: Timestamp) -> Result<StatusSnapshot, StatusError> {
    let mut snapshot = StatusSnapshot {
        taken_at_ms: time(now),
        kill_switch: Some(
            engine
                .kill_switch()
                .map_or_else(KillSwitchStatus::default, |state| KillSwitchStatus {
                    engaged: state.engaged,
                    engagement_id: state.engagement.0.to_vec(),
                    changed_at_ms: time(state.changed_at),
                }),
        ),
        strategy_packages: engine
            .installed()
            .iter()
            .map(|strategy| proto::StrategyPackage {
                strategy: Some(version_message(&StrategyVersion::of(strategy))),
                manifest: strategy.manifest_text().to_owned(),
            })
            .collect(),
        ..StatusSnapshot::default()
    };
    for id in engine.deployments() {
        let (Some(deployment), Some(envelope), Some(ledger)) = (
            engine.deployment(id),
            engine.envelope(id),
            engine.ledger(id),
        ) else {
            continue;
        };
        let mut bytes = [0; 16];
        hex::decode_to_slice(id, &mut bytes)
            .map_err(|_| StatusError::DeploymentId(id.to_owned()))?;
        let state = match deployment.status() {
            Status::Ended => DeploymentState::Ended,
            // The strategy may not have heard of it yet.
            _ if ledger.pause().is_some() => DeploymentState::Paused,
            Status::Paused => DeploymentState::Paused,
            Status::New | Status::Running => DeploymentState::Running,
        };
        let causes = ledger.pause().map_or(&[][..], |pause| &pause.causes);
        snapshot.deployments.push(DeploymentStatus {
            deployment_id: bytes.to_vec(),
            envelope: Some(envelope_message(envelope)),
            params: deployment.params().to_owned(),
            state: state.into(),
            pause_reasons: causes
                .iter()
                .map(|cause| pause_reason(cause.reason).into())
                .collect(),
            pause_id: ledger
                .last_pause()
                .map_or_else(Vec::new, |pause| pause.0.to_vec()),
            started_at_ms: time(ledger.deployed_at()),
            state_changed_at_ms: time(ledger.standing_since()),
            strategy_view: deployment.view().map(str::to_owned),
            end: ledger.end_receipt().map(end_receipt),
            resume_after_position_change: Some(deployment.manifest().resume_after_position_change),
            strategy_pause_reason: causes
                .iter()
                .find(|cause| cause.reason == PauseReason::StrategyRequested)
                .map(|cause| cause.message.clone()),
        });
        let writes = engine.open_writes(id)?;
        let summary = LedgerSummary {
            writes_in_flight: writes.in_flight,
            writes_unresolved: writes.unresolved,
            ..ledger_summary(bytes, ledger)
        };
        snapshot.ledgers.push(summary);
    }
    Ok(snapshot)
}

pub(crate) fn end_receipt(end: &keeper_engine::EndReceipt) -> command::EndReceipt {
    use keeper_events::{OrderKind, Side, TriggerDirection};
    let remaining = end
        .remaining
        .as_ref()
        .map(|orders| command::RemainingOrders {
            orders: orders
                .iter()
                .map(|order| {
                    let terms = &order.terms;
                    let mut result = command::RemainingOrder {
                        cloid: order.cloid.0.to_vec(),
                        market: terms.market.clone(),
                        buy: terms.side == Side::Buy,
                        size: decimal::text(terms.size),
                        reduce_only: terms.reduce_only,
                        ..Default::default()
                    };
                    match &terms.kind {
                        OrderKind::Limit(limit) => result.limit_price = decimal::text(limit.price),
                        OrderKind::Trigger(trigger) => {
                            result.trigger_price = decimal::text(trigger.trigger_price);
                            result.limit_price =
                                trigger.limit_price.map_or_else(String::new, decimal::text);
                            result.stop_loss = trigger.direction == TriggerDirection::StopLoss;
                            result.position_level = trigger.position_level;
                        }
                    }
                    result
                })
                .collect(),
        });
    command::EndReceipt {
        command_id: end.command.map_or_else(Vec::new, |id| id.to_vec()),
        close_position: end.close,
        remaining,
        error: end.error.clone().unwrap_or_default(),
    }
}

fn ledger_summary(id: [u8; 16], ledger: &Ledger) -> LedgerSummary {
    let positions = ledger.markets().iter().filter_map(|(market, state)| {
        let entry_price = state.holding.entry_price()?;
        Some(LedgerPosition {
            market: market.clone(),
            size: decimal::text(state.holding.size),
            entry_price: decimal::text(entry_price.round_dp(PRICE_DECIMALS)),
        })
    });
    // The others are writes that are still on their way.
    let open_orders = ledger.open_orders().filter(|order| order.is_placed());
    LedgerSummary {
        deployment_id: id.to_vec(),
        positions: positions.collect(),
        open_orders: u32::try_from(open_orders.count()).unwrap_or(u32::MAX),
        writes_in_flight: 0,
        writes_unresolved: 0,
        fills: ledger.fills,
        traded_usdc: decimal::text(ledger.traded),
        realized_pnl_usdc: decimal::text(ledger.realized_pnl),
        fees_usdc: decimal::text(ledger.fees),
        funding_usdc: decimal::text(ledger.funding),
        last_fill_at_ms: time(ledger.last_fill_at.unwrap_or(0)),
    }
}

fn envelope_message(envelope: &Envelope) -> command::DeploymentEnvelope {
    // With all digits the user saw: a command to resume repeats them.
    let exact = |value: Decimal| value.to_string();
    command::DeploymentEnvelope {
        strategy: Some(version_message(&envelope.strategy)),
        markets: envelope.markets.clone(),
        allocated_usdc: exact(envelope.allocated_usdc),
        max_leverage: envelope.max_leverage,
        max_open_orders: envelope.max_open_orders,
        max_drawdown_percent: exact(envelope.max_drawdown_percent),
        params_sha256: envelope.params_hash.as_bytes().to_vec(),
    }
}

fn version_message(version: &StrategyVersion) -> command::StrategyVersion {
    command::StrategyVersion {
        publisher: version.publisher.clone(),
        id: version.id.clone(),
        version: version.version.clone(),
        component_sha256: version.component_hash.as_bytes().to_vec(),
        manifest_sha256: version.manifest_hash.as_bytes().to_vec(),
    }
}

/// The other way round. `None` if something is missing or not allowed.
pub fn read_envelope(message: command::DeploymentEnvelope) -> Option<Envelope> {
    let hash = |bytes: Vec<u8>| <[u8; 32]>::try_from(bytes).ok().map(Hash::from);
    let version = message.strategy?;
    if version.publisher.is_empty() || version.id.is_empty() || version.version.is_empty() {
        return None;
    }
    let envelope = Envelope {
        strategy: StrategyVersion {
            publisher: version.publisher,
            id: version.id,
            version: version.version,
            component_hash: hash(version.component_sha256)?,
            manifest_hash: hash(version.manifest_sha256)?,
        },
        markets: message.markets,
        // With all digits, see above.
        allocated_usdc: decimal::parse(&message.allocated_usdc).ok()?,
        max_leverage: message.max_leverage,
        max_open_orders: message.max_open_orders,
        max_drawdown_percent: decimal::parse(&message.max_drawdown_percent).ok()?,
        params_hash: hash(message.params_sha256)?,
    };
    envelope.is_valid().then_some(envelope)
}

const fn pause_reason(reason: PauseReason) -> proto::PauseReason {
    match reason {
        PauseReason::Requested => proto::PauseReason::Requested,
        PauseReason::PositionMismatch => proto::PauseReason::PositionMismatch,
        PauseReason::StrategyFailed => proto::PauseReason::StrategyFailed,
        PauseReason::DrawdownLimit => proto::PauseReason::DrawdownLimit,
        PauseReason::KillSwitch => proto::PauseReason::KillSwitch,
        PauseReason::StrategyRequested => proto::PauseReason::StrategyRequested,
    }
}

pub fn time(time: Timestamp) -> i64 {
    i64::try_from(time).unwrap_or(i64::MAX)
}

/// What has to change for `old` to become `new`, apart from the time.
pub fn changes(old: &StatusSnapshot, new: &StatusSnapshot) -> Vec<StatusChange> {
    let mut changes = Vec::new();
    if let Some(state) = new.kill_switch.as_ref()
        && old.kill_switch.as_ref() != Some(state)
    {
        changes.push(Change::KillSwitch(state.clone()));
    }
    let id = |deployment: &DeploymentStatus| deployment.deployment_id.clone();
    let (changed, removed) = compare(&old.deployments, &new.deployments, id);
    changes.extend(changed.into_iter().map(Box::new).map(Change::Deployment));
    // Its ledger goes with it.
    changes.extend(removed.into_iter().map(Change::RemovedDeploymentId));
    let id = |ledger: &LedgerSummary| ledger.deployment_id.clone();
    let (changed, _) = compare(&old.ledgers, &new.ledgers, id);
    changes.extend(changed.into_iter().map(Change::Ledger));

    let key = |package: &proto::StrategyPackage| {
        let version = package.strategy.clone().unwrap_or_default();
        (
            version.publisher,
            version.id,
            version.version,
            version.component_sha256,
            version.manifest_sha256,
        )
    };
    let (changed, removed) = compare(&old.strategy_packages, &new.strategy_packages, key);
    changes.extend(changed.into_iter().map(Change::StrategyPackage));
    changes.extend(removed.into_iter().map(
        |(publisher, id, version, component_sha256, manifest_sha256)| {
            Change::RemovedStrategy(command::StrategyVersion {
                publisher,
                id,
                version,
                component_sha256,
                manifest_sha256,
            })
        },
    ));
    changes
        .into_iter()
        .map(|change| StatusChange {
            change: Some(change),
        })
        .collect()
}

/// The items that are new or different, and the keys of those that are gone.
fn compare<T: Clone + PartialEq, K: Ord>(
    old: &[T],
    new: &[T],
    key: impl Fn(&T) -> K,
) -> (Vec<T>, Vec<K>) {
    let mut before: BTreeMap<K, &T> = old.iter().map(|item| (key(item), item)).collect();
    let changed = new
        .iter()
        .filter(|item| before.remove(&key(item)) != Some(*item))
        .cloned()
        .collect();
    (changed, before.into_keys().collect())
}
