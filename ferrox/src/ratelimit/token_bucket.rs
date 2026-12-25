use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

const NANOS_PER_MINUTE: u64 = 60_000_000_000;
/// Used tokens are carried over to a new limit in billionths of a token.
const TOKEN: u128 = 1_000_000_000;

/// Lock-free token bucket holding up to `burst` tokens and gaining
/// `requests_per_minute` tokens a minute.
///
/// The whole state is one number: the time at which the bucket will be full
/// again. A request moves it one token's refill time further, and is rejected
/// if the bucket would then need longer to fill than an empty one does. Tokens
/// and refill time therefore always change together, in a single
/// compare-and-swap. This is the generic cell rate algorithm (GCRA).
///
/// Times are nanoseconds since the bucket was created, on the monotonic clock.
///
/// Limits are per gateway instance.
pub struct TokenBucket {
    requests_per_minute: u32,
    burst: u32,
    created: Instant,
    /// When the bucket is full again. In the past, it is full now.
    full_at: AtomicU64,
    /// Time to refill one token, rounded up to a nanosecond.
    /// `None` when `requests_per_minute` is 0, which allows no requests.
    refill_time: Option<u64>,
    /// Time to refill the whole bucket.
    full_refill_time: u64,
    /// Tokens used under an earlier limit that did not fit in this bucket, in
    /// units of 1/[`TOKEN`]. They do not hold up requests under this limit, but
    /// count again under the next one.
    excess: u128,
}

impl TokenBucket {
    /// Create a new, full token bucket.
    ///
    /// - `requests_per_minute`: sustained throughput target
    /// - `burst`: maximum instantaneous burst (token bucket capacity)
    pub fn new(requests_per_minute: u32, burst: u32) -> Self {
        let refill_time = (requests_per_minute > 0)
            .then(|| NANOS_PER_MINUTE.div_ceil(requests_per_minute.into()));
        Self {
            requests_per_minute,
            burst,
            created: Instant::now(),
            full_at: AtomicU64::new(0),
            refill_time,
            full_refill_time: refill_time.unwrap_or(0).saturating_mul(burst.into()),
            excess: 0,
        }
    }

    /// Whether this bucket enforces the given limit.
    pub fn has_limit(&self, requests_per_minute: u32, burst: u32) -> bool {
        self.requests_per_minute == requests_per_minute && self.burst == burst
    }

    /// A bucket for a new limit that keeps the tokens used so far, so that
    /// switching between limits never gives a fresh burst.
    ///
    /// A client that has used more than the new `burst` starts with an empty
    /// bucket rather than a longer wait. The rest is kept in `excess`:
    /// forgetting it would let a client clear its usage by switching to a small
    /// limit and back.
    ///
    /// Neither limit may be 0 requests per minute.
    pub fn with_limit(&self, requests_per_minute: u32, burst: u32) -> Self {
        self.with_limit_at(requests_per_minute, burst, self.now())
    }

    pub(super) fn with_limit_at(&self, requests_per_minute: u32, burst: u32, now: u64) -> Self {
        let mut bucket = Self::new(requests_per_minute, burst);
        let new_refill_time = u128::from(bucket.refill_time.unwrap_or(1));

        let used = self.used_at(now);
        let fits = used.min(u128::from(burst) * TOKEN);
        let missing = (fits * new_refill_time).div_ceil(TOKEN);
        let missing = u64::try_from(missing).unwrap_or(u64::MAX);
        bucket.excess = used - fits;
        bucket.created = self.created;
        bucket.full_at = AtomicU64::new(now.saturating_add(missing));
        bucket
    }

    /// Tokens used and not refilled yet, `excess` included, in units of
    /// 1/[`TOKEN`]. Rounded up, or each change of limit would give some away.
    fn used_at(&self, now: u64) -> u128 {
        let refill_time = u128::from(self.refill_time.unwrap_or(1));
        let full_at = self.full_at.load(Ordering::Acquire);
        let missing = u128::from(full_at.saturating_sub(now));
        let idle = u128::from(now.saturating_sub(full_at));
        (missing * TOKEN).div_ceil(refill_time)
            + self.excess.saturating_sub(idle * TOKEN / refill_time)
    }

    /// Whether this bucket is the same as a new one: everything used, under
    /// this limit or an earlier one, has been refilled.
    pub fn is_unused(&self) -> bool {
        self.used_at(self.now()) == 0
    }

    fn now(&self) -> u64 {
        self.created.elapsed().as_nanos() as u64
    }

    /// Attempt to consume one token.
    ///
    /// If there is none, the error is the time until there is one, or `None` if
    /// the limit allows no requests at all.
    pub fn try_consume(&self) -> Result<(), Option<Duration>> {
        self.try_consume_at(self.now())
    }

    pub(super) fn try_consume_at(&self, now: u64) -> Result<(), Option<Duration>> {
        let Some(refill_time) = self.refill_time.filter(|_| self.burst > 0) else {
            return Err(None);
        };
        let latest = now.saturating_add(self.full_refill_time);
        let mut full_at = self.full_at.load(Ordering::Acquire);
        loop {
            let next = full_at.max(now).saturating_add(refill_time);
            if next > latest {
                return Err(Some(Duration::from_nanos(next - latest)));
            }
            match self.full_at.compare_exchange_weak(
                full_at,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Ok(()),
                // Another request got there first: retry with its value.
                Err(actual) => full_at = actual,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECOND: u64 = 1_000_000_000;

    /// Requests allowed when trying as often as possible at `now`.
    fn drain(bucket: &TokenBucket, now: u64) -> u32 {
        (0..)
            .take_while(|_| bucket.try_consume_at(now).is_ok())
            .count() as u32
    }

    #[test]
    fn allows_up_to_burst() {
        for rpm in [1, 30, 60, 100, 60_000] {
            assert_eq!(drain(&TokenBucket::new(rpm, 5), 0), 5, "{rpm} rpm");
        }
    }

    #[test]
    fn refills_at_the_configured_rate() {
        for rpm in [1, 7, 30, 59, 60, 61, 100, 119, 120, 500, 6000] {
            let bucket = TokenBucket::new(rpm, 1);
            assert!(bucket.try_consume_at(0).is_ok());
            // Try every millisecond for ten minutes.
            let allowed = (1..=600_000)
                .filter(|ms| bucket.try_consume_at(ms * SECOND / 1000).is_ok())
                .count() as u32;
            // With a burst of 1, a token waits up to 1 ms for the next try.
            let least = 600_000 / (60_000 / rpm + 1);
            assert!(
                (least..=rpm * 10).contains(&allowed),
                "{rpm} rpm: {allowed}"
            );
        }
    }

    #[test]
    fn no_token_is_lost_to_rounding() {
        for rpm in [7, 59, 100, 119, 700] {
            let bucket = TokenBucket::new(rpm, rpm);
            assert_eq!(drain(&bucket, 0), rpm);
            // A microsecond is far more than a minute's rounding.
            let minute = NANOS_PER_MINUTE + 1000;
            assert_eq!(drain(&bucket, minute), rpm, "{rpm} rpm");
        }
    }

    #[test]
    fn a_token_is_available_once_its_refill_time_has_passed() {
        let bucket = TokenBucket::new(30, 1);
        assert!(bucket.try_consume_at(0).is_ok());
        assert!(!bucket.try_consume_at(2 * SECOND - 1).is_ok());
        assert!(bucket.try_consume_at(2 * SECOND).is_ok());
    }

    #[test]
    fn idle_time_never_adds_more_than_burst() {
        let bucket = TokenBucket::new(60, 3);
        assert_eq!(drain(&bucket, 0), 3);
        assert_eq!(drain(&bucket, 3600 * SECOND), 3);
    }

    #[test]
    fn concurrent_requests_share_one_refill() {
        const THREADS: u32 = 8;
        let bucket = TokenBucket::new(600, 50);
        // Each round refills 20 tokens, which only 20 requests may use.
        for (round, want) in [(0, 50), (1, 20), (2, 20), (3, 20)] {
            let now = round * 2 * SECOND;
            let start = std::sync::Barrier::new(THREADS as usize);
            let allowed: u32 = std::thread::scope(|s| {
                let threads: Vec<_> = (0..THREADS)
                    .map(|_| {
                        s.spawn(|| {
                            start.wait();
                            drain(&bucket, now)
                        })
                    })
                    .collect();
                threads.into_iter().map(|t| t.join().unwrap()).sum()
            });
            assert_eq!(allowed, want, "round {round}");
        }
    }

    #[test]
    fn refills_on_the_real_clock() {
        let bucket = TokenBucket::new(6000, 1); // one token every 10 ms
        assert!(bucket.try_consume().is_ok());
        std::thread::sleep(std::time::Duration::from_millis(11));
        assert!(bucket.try_consume().is_ok());
    }

    #[test]
    fn a_limit_of_zero_allows_nothing() {
        for (rpm, burst) in [(0, 0), (0, 5), (60, 0)] {
            assert_eq!(drain(&TokenBucket::new(rpm, burst), SECOND), 0);
        }
    }

    #[test]
    fn the_largest_limits_do_not_overflow() {
        assert!(TokenBucket::new(1, u32::MAX).try_consume_at(SECOND).is_ok());
        assert!(
            TokenBucket::new(u32::MAX, u32::MAX)
                .try_consume_at(SECOND)
                .is_ok()
        );
    }

    #[test]
    fn a_changed_limit_keeps_the_tokens_used() {
        let old = TokenBucket::new(60, 10);
        for _ in 0..5 {
            assert!(old.try_consume_at(0).is_ok());
        }
        for (rpm, burst, left) in [(600, 100, 95), (1, 10, 5), (60, 6, 1), (60, 4, 0)] {
            let new = old.with_limit_at(rpm, burst, 0);
            assert!(new.has_limit(rpm, burst));
            assert_eq!(drain(&new, 0), left, "{rpm} rpm, burst {burst}");
        }
    }

    #[test]
    fn a_changed_limit_refills_at_the_new_rate() {
        // Raised from a very low rate, and cut from a very large burst.
        for (old, new) in [((1, 100), (600, 100)), ((6000, 10_000), (30, 2))] {
            let bucket = TokenBucket::new(old.0, old.1);
            assert_eq!(drain(&bucket, 0), old.1);
            let bucket = bucket.with_limit_at(new.0, new.1, 0);
            assert_eq!(drain(&bucket, 0), 0);
            let refill_time = NANOS_PER_MINUTE / u64::from(new.0);
            assert_eq!(drain(&bucket, refill_time), 1, "{old:?} to {new:?}");
        }
    }

    #[test]
    fn a_small_limit_does_not_clear_usage() {
        let bucket = TokenBucket::new(60, 100);
        assert_eq!(drain(&bucket, 0), 100);
        // One second refills all of the small bucket, but one token only.
        let small = bucket.with_limit_at(60, 1, 0);
        let bucket = small.with_limit_at(60, 100, SECOND);
        assert_eq!(drain(&bucket, SECOND), 1);
        // Idle time under the small limit counts towards the rest.
        let small = bucket.with_limit_at(60, 1, SECOND);
        let bucket = small.with_limit_at(60, 100, 11 * SECOND);
        assert_eq!(drain(&bucket, 11 * SECOND), 10);
    }

    #[test]
    fn switching_limits_never_beats_the_higher_one() {
        let limits = [(60, 100), (60, 1), (7, 3), (119, 40), (1, 100)];
        for a in limits {
            for b in limits {
                for step_ms in [1, 90, 1000, 7001] {
                    let mut bucket = TokenBucket::new(a.0, a.1);
                    let mut allowed = 0;
                    let mut now = 0;
                    for i in 0..2000 {
                        now = i * step_ms * SECOND / 1000;
                        let (rpm, burst) = if i % 2 == 0 { a } else { b };
                        bucket = bucket.with_limit_at(rpm, burst, now);
                        allowed += u64::from(drain(&bucket, now));
                    }
                    let (rpm, burst) = (a.0.max(b.0), a.1.max(b.1));
                    let most = u64::from(burst) + now * u64::from(rpm) / NANOS_PER_MINUTE;
                    assert!(
                        allowed <= most,
                        "{a:?} {b:?} {step_ms} ms: {allowed} > {most}"
                    );
                }
            }
        }
    }

    #[test]
    fn changing_the_largest_limits_does_not_overflow() {
        let empty = TokenBucket::new(u32::MAX, u32::MAX);
        empty
            .full_at
            .store(empty.full_refill_time, Ordering::Release);
        assert!(!empty.try_consume_at(0).is_ok());
        // Refilling this many tokens at 1 a minute takes longer than a u64 holds.
        let slow = empty.with_limit_at(1, u32::MAX, 0);
        assert_eq!(slow.full_at.load(Ordering::Acquire), u64::MAX);
        let small = empty.with_limit_at(1, 1, 0);
        assert!(!small.try_consume_at(0).is_ok());
        assert!(
            !small
                .with_limit_at(u32::MAX, u32::MAX, 0)
                .try_consume_at(0)
                .is_ok()
        );
    }

    #[test]
    fn a_bucket_is_unused_once_everything_is_refilled() {
        let bucket = TokenBucket::new(60, 10);
        assert_eq!(bucket.used_at(0), 0);
        assert_eq!(drain(&bucket, 0), 10);
        assert!(bucket.used_at(10 * SECOND - 1) > 0);
        assert_eq!(bucket.used_at(10 * SECOND), 0);
        // One second refills the small bucket, but not what it can't show.
        let small = bucket.with_limit_at(60, 1, 0);
        assert!(small.used_at(SECOND) > 0);
        assert!(small.used_at(10 * SECOND - 1) > 0);
        assert_eq!(small.used_at(10 * SECOND), 0);
    }

    #[test]
    fn a_rejected_request_is_told_when_to_retry() {
        let bucket = TokenBucket::new(30, 2);
        assert_eq!(drain(&bucket, 0), 2);
        let wait = bucket.try_consume_at(SECOND / 2).unwrap_err().unwrap();
        assert_eq!(wait, Duration::from_millis(1500));
        let then = SECOND / 2 + wait.as_nanos() as u64;
        assert!(bucket.try_consume_at(then - 1).is_err());
        assert!(bucket.try_consume_at(then).is_ok());
        // Waiting does not help here.
        for (rpm, burst) in [(0, 5), (60, 0)] {
            let bucket = TokenBucket::new(rpm, burst);
            assert_eq!(bucket.try_consume_at(0), Err(None));
        }
    }
}
