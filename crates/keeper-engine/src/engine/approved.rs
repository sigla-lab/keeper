//! Commands that can lead to a trade. "How Keeper decides" in `protocol/commands.md`
//! says what is checked and in which order. What comes before the id is not done here:
//! the engine knows no keys.

use std::sync::Arc;

use keeper_events::{MarketInfo, Position, Timestamp};

use super::{By, Engine, Error, Origin, Refusal, Step, Verdict};
use crate::envelope::{Envelope, StrategyVersion};
use crate::host::Strategy;
use crate::ledger::StopId;
use crate::store::{CommandId, DeviceKey, Mandate, Status};

/// How far the clock of a phone may be from Keeper's.
pub const CLOCK_TOLERANCE_MS: u64 = 5 * 60 * 1_000;

/// A command that a phone has signed. Whoever makes one has checked the signature, and
/// that the command is for this Keeper.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Approved {
    /// The same command may arrive more than once, and is carried out once.
    pub id: CommandId,
    /// The device whose command key has signed it.
    pub device: DeviceKey,
    pub issued_at: Timestamp,
    pub expires_at: Timestamp,
    /// The latest engagement of the kill switch the phone knew of.
    pub engagement: Option<StopId>,
    pub what: Loosening,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Loosening {
    Start {
        /// Names the deployment from now on.
        deployment: String,
        envelope: Envelope,
        /// Complete.
        params: String,
    },
    Resume {
        deployment: String,
        /// Has to be that of the deployment.
        envelope: Envelope,
        /// The pause that this ends.
        pause: StopId,
        accept_changed_positions: bool,
    },
    /// End the deployment and close its positions.
    Close {
        deployment: String,
        envelope: Envelope,
    },
    /// Ends [`Approved::engagement`].
    ReleaseKillSwitch,
}

/// What Hyperliquid says, for a start or a resumption.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Circumstances {
    /// Every market of the envelope, unless there is an obstacle.
    pub markets: Vec<MarketInfo>,
    /// Those in the markets of the envelope.
    pub positions: Vec<Position>,
    pub obstacle: Option<Obstacle>,
}

/// Why Hyperliquid would not let the deployment trade.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Obstacle {
    /// A new deployment would get a market with something in it.
    MarketInUse,
    /// The account cannot trade. With a stable name for what is missing.
    NotReady(&'static str),
}

impl Obstacle {
    pub(super) const fn refusal(self) -> Refusal {
        match self {
            Self::MarketInUse => Refusal::MarketInUse,
            Self::NotReady(_) => Refusal::NotReady,
        }
    }
}

impl Engine {
    /// Checks everything about a command that does not need Hyperliquid. `None` if
    /// nothing speaks against it, and then [`Engine::loosen`] is next. Otherwise this is
    /// what became of the command.
    pub fn examine(
        &mut self,
        now: Timestamp,
        command: &Approved,
    ) -> Result<Option<Verdict>, Error> {
        if let Some(earlier) = self.store.command(&command.id)? {
            return Ok(Some(match earlier {
                Ok(()) => self.verdict(&command.id, true),
                Err(refusal) => Verdict::Repeated(Err(refusal)),
            }));
        }
        match self.check(now, command) {
            Ok(()) => Ok(None),
            Err(Error::NotAllowed(refusal)) => {
                self.store.refuse_command(now, &command.id, refusal)?;
                Ok(Some(Verdict::Refused(refusal)))
            }
            Err(error) => Err(error),
        }
    }

    /// Carries out a command, unless that was done before. All checks are made once
    /// more, because time has passed since [`Engine::examine`].
    ///
    /// `circumstances` do not matter for a release or a close. After an error nothing has changed,
    /// and the same command may be given again.
    pub fn loosen(
        &mut self,
        now: Timestamp,
        command: &Approved,
        circumstances: Circumstances,
    ) -> Result<(Verdict, Vec<Step>), Error> {
        if let Some(verdict) = self.examine(now, command)? {
            return Ok((verdict, Vec::new()));
        }
        let obstacle = circumstances.obstacle;
        let error = match self.carry_out(now, command, circumstances) {
            Ok(steps) => return Ok((self.verdict(&command.id, false), steps)),
            Err(error) => error,
        };
        // What went wrong may have done so after it was written down. Then it is in
        // force, and the next poll goes on from there.
        if self.store.command(&command.id)? == Some(Ok(())) {
            self.catch_up(command)?;
            return Ok((self.verdict(&command.id, false), Vec::new()));
        }
        let refusal = match error {
            Error::NotAllowed(refusal) => refusal,
            Error::Params(_) | Error::Refused(_) => Refusal::ParamsMismatch,
            error => return Err(error),
        };
        self.store.refuse_command(now, &command.id, refusal)?;
        let verdict = match (refusal, obstacle) {
            (Refusal::NotReady, Some(Obstacle::NotReady(code))) => Verdict::NotReady(code),
            _ => Verdict::Refused(refusal),
        };
        Ok((verdict, Vec::new()))
    }

    /// Every rule that depends only on what the engine knows itself.
    fn check(&self, now: Timestamp, command: &Approved) -> Result<(), Error> {
        let is_in_time = now.saturating_add(CLOCK_TOLERANCE_MS) >= command.issued_at
            && now <= command.expires_at.saturating_add(CLOCK_TOLERANCE_MS);
        if !is_in_time {
            return Err(Refusal::Expired.into());
        }
        let is_release = command.what == Loosening::ReleaseKillSwitch;
        if !matches!(command.what, Loosening::Close { .. })
            && self.is_kill_switch_engaged() != is_release
        {
            let refusal = if is_release {
                Refusal::WrongState
            } else {
                Refusal::KillSwitchEngaged
            };
            return Err(refusal.into());
        }
        if command.engagement != self.kill_switch.map(|state| state.engagement) {
            return Err(Refusal::Superseded.into());
        }
        match &command.what {
            Loosening::ReleaseKillSwitch => Ok(()),
            Loosening::Close {
                deployment,
                envelope,
            } => {
                let account = self
                    .accounts
                    .get(deployment)
                    .ok_or(Refusal::UnknownDeployment)?;
                if !account.envelope.is_same(envelope) {
                    return Err(Refusal::EnvelopeMismatch.into());
                }
                account.check_end()
            }
            Loosening::Start {
                deployment,
                envelope,
                params,
            } => {
                self.check_free(deployment)?;
                envelope.check(&*self.find(&envelope.strategy)?, params)?;
                self.check_markets_free(envelope)
            }
            Loosening::Resume {
                deployment,
                envelope,
                pause,
                ..
            } => {
                let account = self.accounts.get(deployment);
                let account = account.ok_or(Refusal::UnknownDeployment)?;
                if account.ledger.ending.is_some() {
                    return Err(Refusal::WrongState.into());
                }
                let current = account.ledger.pause();
                let current = current.filter(|_| account.deployment.status() != Status::Ended);
                let current = current.ok_or(Refusal::WrongState)?;
                if current.id != *pause {
                    return Err(Refusal::Superseded.into());
                }
                if !account.envelope.is_same(envelope) {
                    return Err(Refusal::EnvelopeMismatch.into());
                }
                if account.ledger.drawdown_reached() {
                    return Err(Refusal::DrawdownLimit.into());
                }
                if !account.deployment.manifest().resume_after_position_change
                    && current
                        .causes
                        .iter()
                        .any(|cause| cause.reason == crate::PauseReason::PositionMismatch)
                {
                    return Err(Refusal::PositionMismatch.into());
                }
                Ok(())
            }
        }
    }

    fn carry_out(
        &mut self,
        now: Timestamp,
        command: &Approved,
        circumstances: Circumstances,
    ) -> Result<Vec<Step>, Error> {
        let mandate = Mandate {
            id: &command.id,
            device: &command.device,
        };
        match &command.what {
            Loosening::Close { deployment, .. } => {
                self.request_end(deployment, now, command.id, Some(mandate))?;
                Ok(Vec::new())
            }
            Loosening::ReleaseKillSwitch => {
                self.release(Some(mandate), now)?;
                Ok(Vec::new())
            }
            Loosening::Start {
                deployment,
                envelope,
                params,
            } => {
                if let Some(obstacle) = circumstances.obstacle {
                    return Err(obstacle.refusal().into());
                }
                let by = By {
                    origin: Origin::Phone,
                    command: Some(mandate),
                };
                let (id, envelope) = (deployment, envelope.clone());
                let strategy = self.find(&envelope.strategy)?;
                let Circumstances {
                    markets, positions, ..
                } = circumstances;
                self.start_by(by, id, now, strategy, envelope, params, markets, positions)
            }
            Loosening::Resume {
                deployment,
                accept_changed_positions,
                ..
            } => {
                // Whatever is still to be read may lead to another pause.
                self.refresh(deployment)?;
                self.absorb(deployment, now)?;
                self.check(now, command)?;
                let accept = *accept_changed_positions;
                self.resume_by(Some(mandate), deployment, now, circumstances, accept)
            }
        }
    }

    /// Makes the engine agree with the store about a command that is in there.
    fn catch_up(&mut self, command: &Approved) -> Result<(), Error> {
        match &command.what {
            Loosening::ReleaseKillSwitch => self.kill_switch = self.store.kill_switch()?,
            Loosening::Start {
                deployment,
                envelope,
                ..
            } => {
                if !self.accounts.contains_key(deployment) {
                    self.load(deployment, self.find(&envelope.strategy)?)?;
                }
            }
            // It reads the log again by itself.
            Loosening::Resume { .. } => {}
            Loosening::Close { deployment, .. } => self.refresh(deployment)?,
        }
        Ok(())
    }

    /// The strategy with exactly this version, if it is [installed](Self::install).
    #[must_use]
    pub fn installed_version(&self, version: &StrategyVersion) -> Option<Arc<Strategy>> {
        let mut installed = self.installed.iter();
        let found = installed.find(|strategy| StrategyVersion::of(strategy) == *version);
        found.cloned()
    }

    fn find(&self, version: &StrategyVersion) -> Result<Arc<Strategy>, Refusal> {
        self.installed_version(version)
            .ok_or(Refusal::StrategyMismatch)
    }
}
