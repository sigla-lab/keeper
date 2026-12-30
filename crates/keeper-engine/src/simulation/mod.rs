//! Runs deployments against a made-up exchange, on a made-up clock.
//!
//! This is the whole way of an order, with the exchange as the only part that is
//! not real. A backtest is this over candles of the past.

mod margin;
mod venue;

use std::fmt;

use keeper_events::{Decimal, EventPayload, Timestamp};

use crate::deployment::{Error, Step};
use crate::engine::{Answer, Engine, Refusal};
use crate::replay::Input;
pub use venue::{Fault, Fees, Report, SimulatedVenue};

/// How many requests may go out before the clock has to move on. A strategy that
/// answers every rejection with another order would never let it.
const MAX_REQUESTS: usize = 10_000;

#[derive(Debug)]
pub enum SimulationError {
    Engine(Error),
    /// The times go backwards.
    Backwards {
        before: Timestamp,
        time: Timestamp,
    },
    /// The strategy keeps sending without waiting for anything.
    Endless,
    /// Answers and reports about orders come from the simulated exchange, and
    /// starts and stops from the caller.
    Unexpected,
}

impl fmt::Display for SimulationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Engine(error) => error.fmt(f),
            Self::Backwards { before, time } => write!(f, "{time} comes after {before}"),
            Self::Endless => write!(f, "more than {MAX_REQUESTS} requests at the same time"),
            Self::Unexpected => f.write_str("only market data and funding can be fed here"),
        }
    }
}

impl std::error::Error for SimulationError {}

impl From<Error> for SimulationError {
    fn from(error: Error) -> Self {
        Self::Engine(error)
    }
}

/// Where a test ends the program.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Moment {
    /// The ledger says `submitted`, but nothing was sent.
    BeforeSending,
    /// The exchange has it, but the answer is not here.
    BeforeTheAnswer,
}

/// An [`Engine`], a [`SimulatedVenue`] and the time.
pub struct Simulation {
    pub engine: Engine,
    pub venue: SimulatedVenue,
    now: Timestamp,
    /// Tests only: the number of requests until the program dies, and when.
    #[cfg(test)]
    kill: Option<(usize, Moment)>,
}

impl Simulation {
    /// Goes on at `now`. The exchange reports everything that ever happened there
    /// once more, as it does after a restart.
    #[must_use]
    pub fn new(mut engine: Engine, mut venue: SimulatedVenue, now: Timestamp) -> Self {
        engine.simulate();
        Self::fund(&engine, &mut venue);
        venue.reconnect();
        Self {
            engine,
            venue,
            now,
            #[cfg(test)]
            kill: None,
        }
    }

    fn fund(engine: &Engine, venue: &mut SimulatedVenue) {
        if venue.available().is_none() {
            let allocated = engine
                .deployments()
                .filter_map(|id| engine.envelope(id))
                .map(|envelope| envelope.allocated_usdc)
                .sum::<Decimal>();
            if allocated > Decimal::ZERO {
                venue.fund(allocated);
            }
        }
    }

    #[must_use]
    pub const fn now(&self) -> Timestamp {
        self.now
    }

    /// Runs one input for a deployment, after everything that is due before it.
    ///
    /// Candles move the market. While Keeper is offline, nothing happens at the
    /// exchange, because there are no candles from that time.
    pub fn input(&mut self, deployment: &str, input: Input) -> Result<Vec<Step>, SimulationError> {
        match input {
            Input::Event { time, payload } => {
                crate::bounds::check(&payload).map_err(Error::ImplausibleNumber)?;
                if let EventPayload::Funding(payment) = &payload {
                    self.check_funding_market(deployment, &payment.market)?;
                }
                let mut steps = self.run_until(time)?;
                let payload = match payload {
                    EventPayload::CandleClosed(candle) => {
                        self.venue.candle(&candle);
                        // The fills are from before the candle closed.
                        steps.extend(self.take_reports()?);
                        EventPayload::CandleClosed(candle)
                    }
                    EventPayload::Quote(quote) => {
                        self.venue.mark(&quote.market, quote.mark_price, time);
                        steps.extend(self.take_reports()?);
                        EventPayload::Quote(quote)
                    }
                    EventPayload::Funding(payment) => {
                        EventPayload::Funding(self.venue.settle(payment))
                    }
                    _ => return Err(SimulationError::Unexpected),
                };
                steps.extend(self.engine.handle(deployment, time, payload)?);
                steps.extend(self.exchange()?);
                Ok(steps)
            }
            Input::FundingRate {
                time,
                market,
                oracle_price,
                rate,
            } => {
                if oracle_price <= Decimal::ZERO || rate.abs() > Decimal::new(5, 3) {
                    return Err(SimulationError::Unexpected);
                }
                crate::bounds::check_number("oracle price", oracle_price)
                    .map_err(Error::ImplausibleNumber)?;
                crate::bounds::check_number("funding rate", rate)
                    .map_err(Error::ImplausibleNumber)?;
                self.check_funding_market(deployment, &market)?;
                let mut steps = self.run_until(time)?;
                if let Some(payment) = self.venue.funding(&market, time, oracle_price, rate) {
                    steps.extend(self.engine.handle(
                        deployment,
                        time,
                        EventPayload::Funding(payment),
                    )?);
                    steps.extend(self.exchange()?);
                }
                Ok(steps)
            }
            Input::Offline { from, until } => {
                let mut steps = self.run_until(from)?;
                self.set(until)?;
                steps.extend(self.poll(until)?);
                steps.extend(self.exchange()?);
                Ok(steps)
            }
        }
    }

    // Check before advancing the clock or changing the venue's balance.
    fn check_funding_market(&self, deployment: &str, market: &str) -> Result<(), Error> {
        let envelope = self
            .engine
            .envelope(deployment)
            .ok_or(Refusal::UnknownDeployment)?;
        if !envelope.markets.iter().any(|name| name == market) {
            return Err(Error::Unexpected(format!(
                "{deployment} does not trade {market}"
            )));
        }
        Ok(())
    }

    /// Lets the clock run. Every timer goes off exactly on time.
    pub fn run_until(&mut self, time: Timestamp) -> Result<Vec<Step>, SimulationError> {
        // Finishes what an earlier run was interrupted in.
        let mut steps = self.poll(self.now)?;
        steps.extend(self.exchange()?);
        while let Some(at) = self.engine.next_timer().filter(|at| *at <= time) {
            self.set(at.max(self.now))?;
            steps.extend(self.poll(self.now)?);
            steps.extend(self.exchange()?);
        }
        self.set(time)?;
        Ok(steps)
    }

    /// Sends what is to be sent and passes on what comes back, until both sides
    /// have nothing left to say.
    pub fn exchange(&mut self) -> Result<Vec<Step>, SimulationError> {
        Self::fund(&self.engine, &mut self.venue);
        let mut steps = Vec::new();
        if self.engine.deployments().any(|id| {
            self.engine.ledger(id).is_some_and(|ledger| {
                ledger
                    .end_receipt()
                    .is_some_and(|end| end.remaining.is_none())
            })
        }) {
            steps.extend(self.poll(self.now)?);
        }
        for _ in 0..MAX_REQUESTS {
            steps.extend(self.take_reports()?);
            if let Some(request) = self.engine.next_request(self.now)? {
                #[cfg(test)]
                self.die_at(Moment::BeforeSending)?;
                let answer = self.venue.send(&request, self.now);
                #[cfg(test)]
                self.die_at(Moment::BeforeTheAnswer)?;
                steps.extend(self.engine.answered(self.now, request.id, answer)?);
                continue;
            }
            let mut found = false;
            for request in self.engine.unresolved()? {
                let answer = self.venue.look_up(request.id);
                found |= answer != Answer::Unknown;
                steps.extend(self.engine.answered(self.now, request.id, answer)?);
            }
            if !found {
                let ids: Vec<_> = self
                    .engine
                    .deployments()
                    .filter(|id| self.engine.recovering(id))
                    .map(str::to_owned)
                    .collect();
                for id in ids {
                    let recovered = self.venue.reconcile(&mut self.engine, &id, self.now)?;
                    found |= !recovered.is_empty();
                    steps.extend(recovered);
                }
                if found {
                    continue;
                }
                let checks = self.engine.end_checks()?;
                if checks.is_empty() {
                    return Ok(steps);
                }
                for check in checks {
                    let ledger = self.engine.ledger(&check.deployment).unwrap();
                    let positions = ledger
                        .markets()
                        .keys()
                        .map(|market| (market.clone(), self.venue.position(market)))
                        .collect();
                    self.engine.confirm_end(
                        self.now,
                        &check,
                        &positions,
                        &self.venue.open_sizes(),
                    )?;
                }
                if self.engine.end_checks()?.is_empty() {
                    continue;
                }
                return Ok(steps);
            }
        }
        Err(SimulationError::Endless)
    }

    fn take_reports(&mut self) -> Result<Vec<Step>, SimulationError> {
        let mut steps = Vec::new();
        while let Some(report) = self.venue.next_report() {
            // The exchange knows an order by its id only.
            if let Some((deployment, _)) = self.engine.owner(report.order)? {
                let reports = match report.payload {
                    EventPayload::Liquidation(exit) => {
                        self.engine.liquidate(&deployment, self.now, exit)?
                    }
                    payload => self.engine.handle(&deployment, self.now, payload)?,
                };
                steps.extend(reports);
            }
        }
        Ok(steps)
    }

    fn poll(&mut self, now: Timestamp) -> Result<Vec<Step>, SimulationError> {
        let steps = self.engine.poll(now)?;
        Ok(steps.into_iter().flat_map(|(_, steps)| steps).collect())
    }

    fn set(&mut self, time: Timestamp) -> Result<(), SimulationError> {
        if time < self.now {
            return Err(SimulationError::Backwards {
                before: self.now,
                time,
            });
        }
        self.now = time;
        Ok(())
    }

    #[cfg(test)]
    fn die_at(&mut self, moment: Moment) -> Result<(), SimulationError> {
        match &mut self.kill {
            Some((0, when)) if *when == moment => {
                Err(Error::Unexpected("the test ends the program here".into()).into())
            }
            Some((left, _)) if moment == Moment::BeforeTheAnswer => {
                *left = left.saturating_sub(1);
                Ok(())
            }
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests;
