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
/// `ferrox-cp/src/budget_period.rs` has the same function, and the two must agree. Both are
/// tested with `testdata/budget_periods.json`.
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

    #[test]
    fn matches_the_shared_cases() {
        #[derive(serde::Deserialize)]
        struct Case {
            case: String,
            period: String,
            anchor: DateTime<Utc>,
            now: DateTime<Utc>,
            start: DateTime<Utc>,
            end: DateTime<Utc>,
        }
        let cases = include_str!("../../testdata/budget_periods.json");
        let cases: Vec<Case> = serde_json::from_str(cases).unwrap();
        assert!(!cases.is_empty());
        for c in cases {
            let got = current_period(c.anchor, &c.period, c.now);
            assert_eq!(got, Some((c.start, c.end)), "{}", c.case);
        }
    }

    #[test]
    fn dates_out_of_range_have_no_period() {
        let now = Utc::now();
        for period in ["daily", "monthly"] {
            assert_eq!(current_period(DateTime::<Utc>::MAX_UTC, period, now), None);
        }
    }
}
