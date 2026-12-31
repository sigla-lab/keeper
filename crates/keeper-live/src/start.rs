//! What has to be right before a new deployment starts.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use keeper_engine::manifest::Channel;
use keeper_engine::{Envelope, Strategy};
use keeper_events::{Decimal, IntentKind, MarketClass, MarketInfo, Position, Timestamp};
use keeper_hyperliquid::Address;
use keeper_hyperliquid_client::{FundsMode, Market, NamedAgent, ReadError, Role};

use crate::builder;
use crate::exchange::Exchange;
use crate::reconcile::Snapshot;

/// The name the account has to approve the agent under. Approving another agent with
/// the same name replaces the first, so an account has one Keeper at a time. See
/// <https://hyperliquid.gitbook.io/hyperliquid-docs/for-developers/api/nonces-and-api-wallets>.
pub const AGENT_NAME: &str = "sigla-keeperd";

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
    /// It was approved until then.
    AgentExpired {
        agent: Address,
        since: Timestamp,
    },
    /// It is approved, but under another name, or without one.
    AgentNameWrong {
        agent: Address,
        name: Option<String>,
    },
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

impl NotReady {
    /// A stable name for programs, as in `CommandRejected.detail` of the protocol.
    #[must_use]
    pub const fn code(&self) -> &'static str {
        match self {
            Self::ClockIsWrong(_) => "clock-is-wrong",
            Self::AgentNotApproved(_) => "agent-not-approved",
            Self::AgentExpired { .. } => "agent-expired",
            Self::AgentNameWrong { .. } => "agent-name-wrong",
            Self::NoSuchMarket(_) => "no-such-market",
            Self::MarketInUse { .. } => "market-in-use",
            Self::FundsOnSpotSide { .. } => "funds-on-spot-side",
            Self::NotEnoughFunds { .. } => "not-enough-funds",
            Self::UnknownFundsMode(_) => "unknown-funds-mode",
            Self::NotSupported(_) => "not-supported",
        }
    }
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
            Self::AgentNotApproved(agent) => {
                write!(f, "the account has not approved the agent {agent}")
            }
            Self::AgentExpired { agent, .. } => write!(
                f,
                "the approval of the agent {agent} has expired. Hyperliquid does not take \
                 the same agent twice, so Keeper needs a new one"
            ),
            Self::AgentNameWrong { agent, name } => {
                write!(f, "the account has approved the agent {agent} ")?;
                match name {
                    Some(name) => write!(f, "under the name {name:?}")?,
                    None => f.write_str("without a name")?,
                }
                write!(f, " and not as {AGENT_NAME}")
            }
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

/// What Hyperliquid says about the agent.
#[derive(Debug)]
pub struct Approval {
    listed: Option<NamedAgent>,
    /// Asked only if it is not listed.
    role: Option<Role>,
}

impl Approval {
    pub async fn read(exchange: &impl Exchange) -> Result<Self, ReadError> {
        let agent = exchange.agent();
        let mut agents = exchange.named_agents().await?.into_iter();
        let listed = agents.find(|listed| listed.address == agent);
        let role = match listed {
            Some(_) => None,
            None => Some(exchange.agent_role().await?),
        };
        Ok(Self { listed, role })
    }

    /// Whether the agent can trade for the account, and if so, until when.
    /// `seen_until` is what this has said before: some time after an approval has
    /// expired, Hyperliquid knows nothing about it any more.
    pub fn check(
        &self,
        account: Address,
        agent: Address,
        now: Timestamp,
        seen_until: Option<Timestamp>,
    ) -> Result<Option<Timestamp>, NotReady> {
        let expired = |until: Option<Timestamp>| until.filter(|until| *until <= now);
        let Some(listed) = &self.listed else {
            return Err(if self.role == Some(Role::Agent { user: account }) {
                NotReady::AgentNameWrong { agent, name: None }
            } else if let Some(since) = expired(seen_until) {
                NotReady::AgentExpired { agent, since }
            } else {
                NotReady::AgentNotApproved(agent)
            });
        };
        if listed.name != AGENT_NAME {
            let name = Some(listed.name.clone());
            return Err(NotReady::AgentNameWrong { agent, name });
        }
        match expired(listed.valid_until) {
            Some(since) => Err(NotReady::AgentExpired { agent, since }),
            None => Ok(listed.valid_until),
        }
    }
}

/// Everything to ask Hyperliquid before a deployment starts or goes on.
pub struct Readings {
    pub approval: Approval,
    pub facts: Facts,
    /// The highest builder fee the account approved. `None` if there is no builder.
    pub approved_fee: Option<u32>,
}

impl Readings {
    pub async fn read(exchange: &impl Exchange, markets: &[String]) -> Result<Self, ReadError> {
        let approval = Approval::read(exchange).await?;
        let approved_fee = match builder::address(exchange.network()) {
            Some(builder) => Some(exchange.max_builder_fee(builder).await?),
            None => None,
        };
        let facts = Facts::read(exchange, markets).await?;
        Ok(Self {
            approval,
            facts,
            approved_fee,
        })
    }
}

/// What the start of a deployment needs from Hyperliquid.
pub struct Facts {
    snapshot: Snapshot,
    markets: Vec<Market>,
    marks: BTreeMap<String, Decimal>,
    mode: FundsMode,
    spot_usdc: Decimal,
}

impl Facts {
    pub async fn read(exchange: &impl Exchange, names: &[String]) -> Result<Self, ReadError> {
        let markets = exchange.markets().await?;
        let mut marks = BTreeMap::new();
        for market in &markets {
            if !market.is_delisted && names.contains(&market.name) {
                let mark = exchange.mark_price(&market.name).await?;
                if mark <= Decimal::ZERO {
                    return Err(ReadError::Unreadable {
                        body: mark.to_string(),
                        reason: format!("non-positive mark for {}", market.name),
                    });
                }
                marks.insert(market.name.clone(), mark);
            }
        }
        Ok(Self {
            markets,
            marks,
            mode: exchange.funds_mode().await?,
            spot_usdc: exchange.spot_usdc().await?,
            // Last, because it is what changes most.
            snapshot: Snapshot::take(exchange, []).await?,
        })
    }

    /// Whether `new` can start, and the markets it gets.
    pub fn check(&self, new: &NewDeployment) -> Result<Vec<MarketInfo>, NotReady> {
        supported(new)?;
        let infos = self.infos(&new.envelope.markets)?;
        self.check_all_unused(&new.envelope.markets)?;
        self.check_funds(new.envelope.allocated_usdc)?;
        Ok(infos)
    }

    /// What Hyperliquid says about these markets.
    pub fn infos(&self, markets: &[String]) -> Result<Vec<MarketInfo>, NotReady> {
        let mut infos = Vec::new();
        for name in markets {
            let market = self
                .markets
                .iter()
                .find(|market| market.name == *name && !market.is_delisted)
                .ok_or_else(|| NotReady::NoSuchMarket(name.clone()))?;
            infos.push(MarketInfo {
                market: name.clone(),
                class: MarketClass::Perp,
                size_decimals: market.size_decimals,
                max_leverage: Some(market.max_leverage),
                mark_price: Some(
                    *self
                        .marks
                        .get(name)
                        .ok_or_else(|| NotReady::NoSuchMarket(name.clone()))?,
                ),
            });
        }
        Ok(infos)
    }

    /// The positions in these markets.
    pub fn positions(&self, markets: &[String]) -> Vec<Position> {
        let positions = self.snapshot.state.positions.iter();
        positions
            .filter(|position| markets.contains(&position.market))
            .map(|position| Position {
                market: position.market.clone(),
                size: position.size,
                entry_price: position.entry_price,
            })
            .collect()
    }

    /// A resume needs the same book as recovery, including the quantities
    /// still open. A fill or cancellation may be ahead of its report.
    pub(crate) fn matches_ledger(&self, ledger: &keeper_engine::Ledger) -> bool {
        let snapshot = &self.snapshot;
        ledger
            .last_fill_at
            .is_none_or(|time| time <= snapshot.state.time)
            && crate::reconcile::differences(ledger, snapshot).is_empty()
            && ledger.open_orders().all(|own| {
                snapshot.orders.iter().any(|order| {
                    crate::reconcile::matches(ledger, own, order)
                        && order.remaining_size == own.terms.size
                })
            })
    }

    pub fn check_all_unused(&self, markets: &[String]) -> Result<(), NotReady> {
        let mut markets = markets.iter();
        markets.try_for_each(|market| self.check_unused(market))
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
