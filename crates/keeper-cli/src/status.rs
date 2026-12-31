//! What the program that runs is doing, for people.

use std::error::Error;
use std::fmt::{self, Display, Write};

use keeper_channel::local;
use keeper_events::Timestamp;
use keeper_protocol::sigla::keeper::status::v1::{
    DeploymentState, DeploymentStatus, LedgerSummary, PauseReason, StatusSnapshot,
};

use crate::daemon::Data;
use crate::time;

/// Tells what the Keeper that runs is doing.
#[derive(clap::Args)]
pub struct Arguments {
    #[command(flatten)]
    data: Data,
}

impl Arguments {
    pub fn run(&self) -> Result<(), Box<dyn Error>> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let status = runtime.block_on(local::read_status(&self.data.socket()))?;
        print!("{}", text(&status)?);
        Ok(())
    }
}

fn text(status: &StatusSnapshot) -> Result<String, fmt::Error> {
    let mut out = String::new();
    let switch = status.kill_switch.clone().unwrap_or_default();
    if switch.engaged {
        let since = moment(switch.changed_at_ms);
        writeln!(out, "kill switch: ENGAGED since {since}")?;
    } else {
        writeln!(out, "kill switch: not engaged")?;
    }
    if status.deployments.is_empty() {
        writeln!(out, "no deployments")?;
    }
    for deployment in &status.deployments {
        let id = &deployment.deployment_id;
        let mut ledgers = status.ledgers.iter();
        describe(&mut out, deployment)?;
        if let Some(ledger) = ledgers.find(|ledger| ledger.deployment_id == *id) {
            sum_up(&mut out, ledger)?;
        }
    }
    Ok(out)
}

fn describe(out: &mut String, deployment: &DeploymentStatus) -> fmt::Result {
    let envelope = deployment.envelope.clone().unwrap_or_default();
    let strategy = envelope.strategy.unwrap_or_default();
    let state = match deployment.state() {
        DeploymentState::Running => "running",
        DeploymentState::Paused => "PAUSED",
        DeploymentState::Ended => "ended",
        DeploymentState::Unspecified => "unknown",
    };
    writeln!(out)?;
    writeln!(
        out,
        "deployment {}: {} {} in {}, {state} since {}",
        hex::encode(&deployment.deployment_id),
        strategy.id,
        strategy.version,
        envelope.markets.join(", "),
        moment(deployment.state_changed_at_ms)
    )?;
    if let Some(end) = &deployment.end {
        if !end.error.is_empty() {
            writeln!(out, "  close failed: {}", end.error)?;
        }
        if let Some(remaining) = &end.remaining {
            writeln!(out, "  orders at settlement: {}", remaining.orders.len())?;
            for order in &remaining.orders {
                writeln!(
                    out,
                    "    {} {} {} {} stop at {}",
                    hex::encode(&order.cloid),
                    if order.buy { "buy" } else { "sell" },
                    order.size,
                    order.market,
                    order.trigger_price
                )?;
            }
        } else {
            writeln!(out, "  ending, waiting for Hyperliquid")?;
        }
    }
    if let Some(reason) = &deployment.strategy_pause_reason {
        writeln!(out, "  Strategy: {reason:?}")?;
    }
    for reason in deployment.pause_reasons() {
        let reason = match reason {
            PauseReason::Requested => "someone asked for it",
            PauseReason::PositionMismatch
                if deployment.resume_after_position_change == Some(false) =>
            {
                "Hyperliquid has other positions or orders. This deployment cannot resume. Choose end or close."
            }
            PauseReason::PositionMismatch => "Hyperliquid has other positions or orders",
            PauseReason::StrategyFailed => "the strategy failed",
            PauseReason::DrawdownLimit => "it lost as much as it may",
            PauseReason::KillSwitch => "the kill switch was engaged",
            PauseReason::StrategyRequested => "the strategy asked for a pause",
            PauseReason::Unspecified => "unknown",
        };
        writeln!(out, "  paused because: {reason}")?;
    }
    Ok(())
}

fn sum_up(out: &mut String, ledger: &LedgerSummary) -> fmt::Result {
    for position in &ledger.positions {
        let (size, market, price) = (&position.size, &position.market, &position.entry_price);
        writeln!(out, "  position: {size} {market}, entered at {price}")?;
    }
    writeln!(
        out,
        "  orders: {} open, {} on their way, {} being looked up",
        ledger.open_orders, ledger.writes_in_flight, ledger.writes_unresolved
    )?;
    writeln!(
        out,
        "  fills: {}, {} USDC traded",
        ledger.fills, ledger.traded_usdc
    )?;
    writeln!(
        out,
        "  realized: {} USDC, fees {}, funding {}",
        ledger.realized_pnl_usdc, ledger.fees_usdc, ledger.funding_usdc
    )
}

fn moment(time: i64) -> impl Display {
    time::text(Timestamp::try_from(time).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use keeper_protocol::prost::Message;
    use keeper_protocol::sigla::keeper::status::v1::{StatusUpdate, status_update::Update};

    use super::*;

    #[test]
    fn everything_that_matters_is_there() {
        let vectors: serde_json::Value =
            serde_json::from_str(include_str!("../../../protocol/vectors/status.json")).unwrap();
        let mut messages = vectors["messages"].as_array().unwrap().iter();
        let snapshot = messages.find(|m| m["name"] == "snapshot").unwrap();
        let bytes = hex::decode(snapshot["encoded"].as_str().unwrap()).unwrap();
        let update = StatusUpdate::decode(&*bytes).unwrap().update;
        let Some(Update::Snapshot(mut snapshot)) = update else {
            panic!("not a snapshot");
        };
        assert_eq!(
            text(&snapshot).unwrap(),
            "kill switch: not engaged

deployment 27a9997721aa170df6f38add8c64ea8c: dca 0.1.0 in BTC, running since 2026-12-26T02:00:00.000Z
  position: 0.00104 BTC, entered at 96153.8
  orders: 0 open, 0 on their way, 1 being looked up
  fills: 2, 99.999952 USDC traded
  realized: 0 USDC, fees 0.094999, funding -0.0125
"
        );
        let deployment = &mut snapshot.deployments[0];
        deployment.set_state(DeploymentState::Paused);
        deployment.push_pause_reasons(PauseReason::DrawdownLimit);
        deployment.resume_after_position_change = Some(false);
        deployment.push_pause_reasons(PauseReason::PositionMismatch);
        snapshot.kill_switch.as_mut().unwrap().engaged = true;
        let text = text(&snapshot).unwrap();
        for part in [
            "ENGAGED since",
            "PAUSED since",
            "it lost as much",
            "cannot resume",
            "end or close",
        ] {
            assert!(text.contains(part), "{text}");
        }
    }
}
