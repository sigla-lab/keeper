//! Whether the clock of this machine can be relied on, and what time it is if not.
//!
//! A wrong clock does harm in three ways: requests expire before they arrive or long
//! after they should, strategies take old prices for new ones, and the log of a
//! deployment, whose time never goes backwards, gets stuck in the future. So the
//! engine is not told any time that was not compared with Hyperliquid's.

use std::time::Duration;

use keeper_events::Timestamp;

/// How far the clock may be from Hyperliquid's before nothing is opened any more.
///
/// It cannot be measured much better than that: the time Hyperliquid tells is that
/// of its latest block. On testnet it was up to 2.4 seconds old when it got here.
pub const MAX_SKEW_MS: u64 = 5_000;

/// Nothing is learned from an answer that took longer than this.
const MAX_ROUND_TRIP_MS: u64 = MAX_SKEW_MS;

/// One look at Hyperliquid's clock.
#[derive(Clone, Copy, Debug)]
pub struct Reading {
    /// This machine's clock when the question was sent and when the answer came.
    pub asked: Timestamp,
    pub answered: Timestamp,
    /// Hyperliquid's clock.
    pub exchange: Timestamp,
}

#[derive(Debug, Default)]
pub struct Clock {
    /// Wall clock and a clock that only counts, at the latest reading.
    checked_at: Option<(Timestamp, Duration)>,
    /// How far the wall clock is ahead. 0 if it is not further than allowed.
    ahead: i64,
}

impl Clock {
    /// Whether the time can be told: it was compared with Hyperliquid's, and the
    /// wall clock has gone on evenly since. After a jump, or when the machine was
    /// asleep, it has to be compared again.
    ///
    /// `counting` is from a clock that never jumps.
    pub fn is_known(&self, wall: Timestamp, counting: Duration) -> bool {
        self.checked_at.is_some_and(|(wall_then, counting_then)| {
            let passed = counting.saturating_sub(counting_then).as_millis();
            let expected = wall_then + u64::try_from(passed).unwrap_or(u64::MAX / 2);
            wall.abs_diff(expected) <= MAX_SKEW_MS
        })
    }

    pub const fn was_checked(&self) -> bool {
        self.checked_at.is_some()
    }

    /// Whether the wall clock is right.
    pub const fn is_right(&self) -> bool {
        self.ahead == 0
    }

    /// How far the wall clock is ahead, in milliseconds. Negative if it is behind.
    pub const fn ahead(&self) -> i64 {
        self.ahead
    }

    /// The time to go by. If the wall clock is wrong, this is Hyperliquid's.
    pub fn now(&self, wall: Timestamp) -> Timestamp {
        wall.saturating_add_signed(self.ahead.saturating_neg())
    }

    /// Takes in a reading. Returns `false` if it is no use.
    pub fn check(&mut self, reading: Reading, counting: Duration) -> bool {
        let Reading {
            asked,
            answered,
            exchange,
        } = reading;
        if answered < asked || answered - asked > MAX_ROUND_TRIP_MS {
            return false;
        }
        // Somewhere in between, the two clocks were compared.
        let ahead = if exchange < asked {
            i64::try_from(asked - exchange).unwrap_or(i64::MAX)
        } else if exchange > answered {
            i64::try_from(exchange - answered).map_or(i64::MIN, i64::saturating_neg)
        } else {
            0
        };
        self.ahead = if ahead.unsigned_abs() > MAX_SKEW_MS {
            ahead
        } else {
            0
        };
        self.checked_at = Some((answered, counting));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const T: Timestamp = 1_800_000_000_000;

    fn seconds(count: u64) -> Duration {
        Duration::from_secs(count)
    }

    fn checked(exchange: Timestamp) -> Clock {
        let mut clock = Clock::default();
        let reading = Reading {
            asked: T,
            answered: T + 400,
            exchange,
        };
        assert!(clock.check(reading, seconds(10)));
        clock
    }

    #[test]
    fn a_small_difference_is_ignored_and_a_large_one_made_up_for() {
        for exchange in [T - 5_000, T - 1_500, T + 200, T + 5_400] {
            let clock = checked(exchange);
            assert!(clock.is_right(), "{exchange}");
            assert_eq!(clock.now(T + 400), T + 400);
        }
        // An hour ahead, and ten seconds behind.
        for (exchange, ahead) in [(T - 3_600_000, 3_600_000), (T + 10_400, -10_000)] {
            let clock = checked(exchange);
            assert!(!clock.is_right());
            assert_eq!(clock.ahead(), ahead);
            assert_eq!(
                clock.now(T + 1_000),
                (T + 1_000).saturating_add_signed(-ahead)
            );
        }
    }

    #[test]
    fn after_a_jump_or_a_sleep_the_time_is_not_known() {
        assert!(!Clock::default().is_known(T, seconds(0)));
        let clock = checked(T);
        assert!(clock.is_known(T + 60_400, seconds(70)));
        // Set forward by a day, set back, and asleep for an hour, during which the
        // other clock stood still.
        for wall in [T + 86_400_000, T - 60_000, T + 3_600_000] {
            assert!(!clock.is_known(wall, seconds(11)), "{wall}");
        }
    }

    #[test]
    fn a_slow_answer_says_nothing() {
        let mut clock = Clock::default();
        let reading = Reading {
            asked: T,
            answered: T + 5_001,
            exchange: T,
        };
        assert!(!clock.check(reading, seconds(10)));
        assert!(!clock.is_known(T + 5_001, seconds(10)));
    }
}
