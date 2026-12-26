//! Times for people to read.

use keeper_events::Timestamp;

/// Such as `2027-01-15T08:00:00.123Z`.
pub fn text(time: Timestamp) -> String {
    let (days, rest) = (time / 86_400_000, time % 86_400_000);
    let (hours, minutes) = (rest / 3_600_000, rest / 60_000 % 60);
    let (seconds, milliseconds) = (rest / 1_000 % 60, rest % 1_000);

    // The civil calendar, with years that begin in March, so that the leap day is
    // the last day: https://howardhinnant.github.io/date_algorithms.html
    let days = days + 719_468;
    let (era, day) = (days / 146_097, days % 146_097);
    let year = (day - day / 1_460 + day / 36_524 - day / 146_096) / 365;
    let day = day - (365 * year + year / 4 - year / 100);
    let month = (5 * day + 2) / 153;
    let day = day - (153 * month + 2) / 5 + 1;
    let month = if month < 10 { month + 3 } else { month - 9 };
    let year = year + era * 400 + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{hours:02}:{minutes:02}:{seconds:02}.{milliseconds:03}Z")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn leap_days_and_ends_of_years() {
        // From `date -u -r`.
        for (time, expected) in [
            (0, "1970-01-01T00:00:00.000Z"),
            (951_782_400_000, "2000-02-29T00:00:00.000Z"),
            (1_767_225_599_999, "2025-12-31T23:59:59.999Z"),
            (1_798_282_230_332, "2026-12-26T10:50:30.332Z"),
            (1_835_395_200_000, "2028-02-29T00:00:00.000Z"),
        ] {
            assert_eq!(text(time), expected);
        }
    }
}
