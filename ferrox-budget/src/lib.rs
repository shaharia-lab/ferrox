//! When a token budget's periods start and end.
//!
//! The control plane sets the start of the first period and the gateway counts
//! from it, so both use this crate.

use chrono::{DateTime, Datelike, Days, Months, Utc};

/// The budget period that `now` falls in: its start, and its end, which is the
/// start of the next one.
///
/// Period `n` starts `n` days or calendar months after `anchor`, in UTC, and on
/// the last day of a month that is too short. It is always counted from the
/// anchor: adding a month to the previous start would move a budget from the
/// 31st to the 28th for good. A `now` before the anchor, from a clock that is
/// behind, is in the first period.
///
/// `None` if a date is out of range.
pub fn current_period(
    anchor: DateTime<Utc>,
    period: &str,
    now: DateTime<Utc>,
) -> Option<(DateTime<Utc>, DateTime<Utc>)> {
    let monthly = period == "monthly";
    let nth = |n: u32| match monthly {
        true => anchor.checked_add_months(Months::new(n)),
        false => anchor.checked_add_days(Days::new(n.into())),
    };
    let elapsed = match monthly {
        true => months(now) - months(anchor),
        false => (now - anchor).num_days(),
    };
    let mut n = u32::try_from(elapsed.max(0)).ok()?;
    // The period that starts in this calendar month may not have started yet.
    if n > 0 && nth(n)? > now {
        n -= 1;
    }
    Some((nth(n)?, nth(n + 1)?))
}

/// Calendar months since year 0.
fn months(t: DateTime<Utc>) -> i64 {
    i64::from(t.year()) * 12 + i64::from(t.month0())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(time: &str) -> DateTime<Utc> {
        time.parse().unwrap()
    }

    #[test]
    fn periods_are_counted_from_the_anchor() {
        // Period, anchor, now, and the start and end it should give.
        for (period, anchor, now, start, end) in [
            // The first moment.
            (
                "daily",
                "2025-03-10T08:30:00Z",
                "2025-03-10T08:30:00Z",
                "2025-03-10T08:30:00Z",
                "2025-03-11T08:30:00Z",
            ),
            // Just before a day ends.
            (
                "daily",
                "2025-03-10T08:30:00Z",
                "2025-03-11T08:29:59.999Z",
                "2025-03-10T08:30:00Z",
                "2025-03-11T08:30:00Z",
            ),
            // The moment a day ends.
            (
                "daily",
                "2025-03-10T08:30:00Z",
                "2025-03-11T08:30:00Z",
                "2025-03-11T08:30:00Z",
                "2025-03-12T08:30:00Z",
            ),
            // Many days later, over a new year.
            (
                "daily",
                "2024-12-30T23:00:00Z",
                "2025-01-02T22:00:00Z",
                "2025-01-01T23:00:00Z",
                "2025-01-02T23:00:00Z",
            ),
            // A day around a leap day.
            (
                "daily",
                "2024-02-28T00:00:00Z",
                "2024-02-29T12:00:00Z",
                "2024-02-29T00:00:00Z",
                "2024-03-01T00:00:00Z",
            ),
            // The first month.
            (
                "monthly",
                "2025-01-15T10:00:00Z",
                "2025-01-20T00:00:00Z",
                "2025-01-15T10:00:00Z",
                "2025-02-15T10:00:00Z",
            ),
            // Just before a month ends.
            (
                "monthly",
                "2025-01-15T10:00:00Z",
                "2025-02-15T09:59:59.999Z",
                "2025-01-15T10:00:00Z",
                "2025-02-15T10:00:00Z",
            ),
            // The moment a month ends.
            (
                "monthly",
                "2025-01-15T10:00:00Z",
                "2025-02-15T10:00:00Z",
                "2025-02-15T10:00:00Z",
                "2025-03-15T10:00:00Z",
            ),
            // 31st, in January.
            (
                "monthly",
                "2025-01-31T06:00:00Z",
                "2025-02-10T00:00:00Z",
                "2025-01-31T06:00:00Z",
                "2025-02-28T06:00:00Z",
            ),
            // 31st, from a short February.
            (
                "monthly",
                "2025-01-31T06:00:00Z",
                "2025-03-01T00:00:00Z",
                "2025-02-28T06:00:00Z",
                "2025-03-31T06:00:00Z",
            ),
            // 31st, from a leap February.
            (
                "monthly",
                "2024-01-31T06:00:00Z",
                "2024-03-01T00:00:00Z",
                "2024-02-29T06:00:00Z",
                "2024-03-31T06:00:00Z",
            ),
            // 31st, back to the 31st after a short month.
            (
                "monthly",
                "2025-01-31T06:00:00Z",
                "2025-05-31T06:00:00Z",
                "2025-05-31T06:00:00Z",
                "2025-06-30T06:00:00Z",
            ),
            // 30th, over February.
            (
                "monthly",
                "2025-01-30T00:00:00Z",
                "2025-02-28T00:00:00Z",
                "2025-02-28T00:00:00Z",
                "2025-03-30T00:00:00Z",
            ),
            // 29th, in a normal February.
            (
                "monthly",
                "2025-01-29T00:00:00Z",
                "2025-03-28T23:59:59Z",
                "2025-02-28T00:00:00Z",
                "2025-03-29T00:00:00Z",
            ),
            // 29th, in a leap February.
            (
                "monthly",
                "2024-01-29T00:00:00Z",
                "2024-02-29T00:00:00Z",
                "2024-02-29T00:00:00Z",
                "2024-03-29T00:00:00Z",
            ),
            // A leap day, a year later.
            (
                "monthly",
                "2024-02-29T00:00:00Z",
                "2025-02-28T00:00:00Z",
                "2025-02-28T00:00:00Z",
                "2025-03-29T00:00:00Z",
            ),
            // A month over a new year.
            (
                "monthly",
                "2024-11-20T12:00:00Z",
                "2025-01-05T00:00:00Z",
                "2024-12-20T12:00:00Z",
                "2025-01-20T12:00:00Z",
            ),
            // A day that starts in the future.
            (
                "daily",
                "2025-03-10T08:30:00Z",
                "2025-03-10T08:29:58Z",
                "2025-03-10T08:30:00Z",
                "2025-03-11T08:30:00Z",
            ),
            // A month that starts in the future.
            (
                "monthly",
                "2025-02-01T00:00:00Z",
                "2025-01-31T23:59:58Z",
                "2025-02-01T00:00:00Z",
                "2025-03-01T00:00:00Z",
            ),
        ] {
            assert_eq!(
                current_period(at(anchor), period, at(now)),
                Some((at(start), at(end))),
                "{period} from {anchor}, at {now}"
            );
        }
    }

    #[test]
    fn dates_out_of_range_have_no_period() {
        for period in ["daily", "monthly"] {
            let period = current_period(DateTime::<Utc>::MAX_UTC, period, Utc::now());
            assert_eq!(period, None);
        }
    }
}
