//! The machine's clock, for whoever drives the engine. The engine itself never
//! looks at one: it is told the time with every event.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use keeper_events::Timestamp;

/// The longest time to sleep in one go.
///
/// `std::thread::sleep` and `Instant` stand still while the machine is asleep, on
/// macOS and on Linux. Someone who sleeps for the hour that is left until a
/// timer, on a machine that is suspended for that hour, wakes up an hour late. So
/// nobody may sleep for long without another look at the clock.
const LONGEST_NAP: Duration = Duration::from_secs(1);

/// The time of day. Unlike `Instant`, it goes on while the machine is asleep.
///
/// It can also jump, in both directions. The engine never lets the time of a
/// deployment go backwards, and takes a jump forward for time it has missed.
#[must_use]
pub fn now() -> Timestamp {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |time| {
            Timestamp::try_from(time.as_millis()).unwrap_or(Timestamp::MAX)
        })
}

/// How long to wait before looking at the clock again, if nothing else happens.
/// `due` is when the next timer goes off.
#[must_use]
pub fn nap(now: Timestamp, due: Option<Timestamp>) -> Duration {
    due.map_or(LONGEST_NAP, |due| {
        Duration::from_millis(due.saturating_sub(now)).min(LONGEST_NAP)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn never_sleeps_for_long() {
        assert_eq!(nap(1_000, None), LONGEST_NAP);
        assert_eq!(nap(1_000, Some(3_601_000)), LONGEST_NAP);
        assert_eq!(nap(1_000, Some(1_250)), Duration::from_millis(250));
        assert_eq!(nap(1_000, Some(900)), Duration::ZERO);
    }

    #[test]
    fn tells_the_time_of_day() {
        // 2025-01-01, in milliseconds.
        assert!(now() > 1_735_689_600_000);
    }
}
