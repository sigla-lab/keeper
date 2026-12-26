//! What has to be right before a new deployment starts.

use std::fmt;
use std::sync::Arc;

use keeper_engine::manifest::{Channel, FeeTier};
use keeper_engine::{Envelope, Strategy};
use keeper_events::{Decimal, IntentKind, MarketClass, MarketInfo};
use keeper_hyperliquid::Address;
use keeper_hyperliquid_client::{FundsMode, Market, ReadError, Role};

use crate::builder;
use crate::exchange::Exchange;
use crate::reconcile::Snapshot;

/// A deployment that does not exist yet.
pub struct NewDeployment {
    pub id: String,
    pub strategy: Arc<Strategy>,
    pub envelope: Envelope,
    /// Complete, see [`keeper_engine::manifest::Manifest::complete_params`].
    pub params: String,
}

/// Why a deployment cannot start. Nothing was done.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum NotReady {
    /// By so many milliseconds; negative if it is behind.
    ClockIsWrong(i64),
    AgentNotApproved(Address),
    NoSuchMarket(String),
    /// There is a position or an order that Keeper did not make.
    MarketInUse {
        market: String,
        by: String,
    },
    /// The money is there, but perpetuals cannot use it.
    FundsOnSpotSide {
        needed: Decimal,
        perp: Decimal,
        spot: Decimal,
    },
    NotEnoughFunds {
        needed: Decimal,
        available: Decimal,
    },
    /// Hyperliquid's name for how the account keeps its money.
    UnknownFundsMode(String),
    /// The strategy needs something that this version cannot do.
    NotSupported(&'static str),
}

impl fmt::Display for NotReady {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ClockIsWrong(ahead) => {
                let direction = if *ahead > 0 { "ahead of" } else { "behind" };
                let by = Decimal::new(*ahead, 3).abs().round_dp(1);
                write!(
                    f,
                    "the clock of this machine is {by} seconds {direction} Hyperliquid's; \
                     set it right first"
                )
            }
            Self::AgentNotApproved(agent) => write!(
                f,
                "the account has not approved the agent {agent}, or the approval has expired"
            ),
            Self::NoSuchMarket(market) => write!(f, "there is no market {market} to trade"),
            Self::MarketInUse { market, by } => write!(
                f,
                "{market} is in use: {by}. A deployment needs a market without any position \
                 or order"
            ),
            Self::FundsOnSpotSide { needed, perp, spot } => write!(
                f,
                "the deployment may use {needed} USDC, but only {perp} are on the perpetual \
                 side of the account. {spot} USDC are on the spot side: move them over first. \
                 Keeper cannot do that, because it takes the key of the account"
            ),
            Self::NotEnoughFunds { needed, available } => write!(
                f,
                "the deployment may use {needed} USDC, but only {available} are free"
            ),
            Self::UnknownFundsMode(mode) => write!(
                f,
                "the account is in the mode {mode:?}, which Keeper does not support"
            ),
            Self::NotSupported(what) => {
                write!(f, "the strategy needs {what}, which this version cannot do")
            }
        }
    }
}

/// What the start of a deployment needs from Hyperliquid.
pub struct Facts {
    snapshot: Snapshot,
    markets: Vec<Market>,
    role: Role,
    mode: FundsMode,
    spot_usdc: Decimal,
}

impl Facts {
    pub async fn read(exchange: &impl Exchange) -> Result<Self, ReadError> {
        Ok(Self {
            markets: exchange.markets().await?,
            role: exchange.agent_role().await?,
            mode: exchange.funds_mode().await?,
            spot_usdc: exchange.spot_usdc().await?,
            // Last, because it is what changes most.
            snapshot: Snapshot::take(exchange, []).await?,
        })
    }

    /// Whether `new` can start, and the markets it gets.
    pub fn check(
        &self,
        new: &NewDeployment,
        account: Address,
        agent: Address,
    ) -> Result<Vec<MarketInfo>, NotReady> {
        supported(new)?;
        if self.role != (Role::Agent { user: account }) {
            return Err(NotReady::AgentNotApproved(agent));
        }
        let mut infos = Vec::new();
        for name in &new.envelope.markets {
            let market = self
                .markets
                .iter()
                .find(|market| market.name == *name && !market.is_delisted)
                .ok_or_else(|| NotReady::NoSuchMarket(name.clone()))?;
            self.check_unused(name)?;
            infos.push(MarketInfo {
                market: name.clone(),
                class: MarketClass::Perp,
                size_decimals: market.size_decimals,
                max_leverage: Some(market.max_leverage),
            });
        }
        self.check_funds(new.envelope.allocated_usdc)?;
        Ok(infos)
    }

    fn check_unused(&self, market: &str) -> Result<(), NotReady> {
        let in_use = |by| {
            Err(NotReady::MarketInUse {
                market: market.into(),
                by,
            })
        };
        let position = self.snapshot.position(market);
        if !position.is_zero() {
            return in_use(format!("there is a position of {}", position.normalize()));
        }
        let mut orders = self.snapshot.orders.iter();
        match orders.find(|order| order.market == market) {
            Some(order) => in_use(format!("the order {} is open", order.order_id)),
            None => Ok(()),
        }
    }

    fn check_funds(&self, needed: Decimal) -> Result<(), NotReady> {
        let (perp, spot) = (self.snapshot.state.withdrawable, self.spot_usdc);
        let available = match &self.mode {
            FundsMode::Separate => perp,
            FundsMode::Unified => spot,
            FundsMode::Other(mode) => return Err(NotReady::UnknownFundsMode(mode.clone())),
        };
        if available >= needed {
            Ok(())
        } else if self.mode == FundsMode::Separate
            && perp.checked_add(spot).is_some_and(|both| both >= needed)
        {
            Err(NotReady::FundsOnSpotSide { needed, perp, spot })
        } else {
            Err(NotReady::NotEnoughFunds { needed, available })
        }
    }
}

fn supported(new: &NewDeployment) -> Result<(), NotReady> {
    let manifest = &new.strategy.manifest();
    let fee: FeeTier = manifest.builder_fee.tier;
    if builder::rate(fee).is_none() {
        return Err(NotReady::NotSupported("a builder fee that is not set yet"));
    }
    // The engine reads the same parameters again and refuses those that are wrong.
    let Ok(declared) = manifest.declared(&new.params) else {
        return Ok(());
    };
    if declared.intents.contains(&IntentKind::ModifyOrder) {
        return Err(NotReady::NotSupported("to change open orders"));
    }
    let mut channels = declared.markets.iter().flat_map(|market| &market.channels);
    if channels.any(|channel| matches!(channel, Channel::Quote { .. })) {
        return Err(NotReady::NotSupported("quotes"));
    }
    Ok(())
}
