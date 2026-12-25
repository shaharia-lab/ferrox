use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

const NANOS_PER_MINUTE: u64 = 60_000_000_000;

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
    created: Instant,
    /// When the bucket is full again. In the past, it is full now.
    full_at: AtomicU64,
    /// Time to refill one token, rounded up to a nanosecond.
    /// `None` when `requests_per_minute` is 0, which allows no requests.
    refill_time: Option<u64>,
    /// Time to refill the whole bucket.
    full_refill_time: u64,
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
            created: Instant::now(),
            full_at: AtomicU64::new(0),
            refill_time,
            full_refill_time: refill_time.unwrap_or(0).saturating_mul(burst.into()),
        }
    }

    /// Attempt to consume one token.
    ///
    /// Returns `true` if the request is allowed, `false` if rate-limited.
    pub fn try_consume(&self) -> bool {
        self.try_consume_at(self.created.elapsed().as_nanos() as u64)
    }

    fn try_consume_at(&self, now: u64) -> bool {
        let Some(refill_time) = self.refill_time else {
            return false;
        };
        let latest = now.saturating_add(self.full_refill_time);
        let mut full_at = self.full_at.load(Ordering::Acquire);
        loop {
            let next = full_at.max(now).saturating_add(refill_time);
            if next > latest {
                return false;
            }
            match self.full_at.compare_exchange_weak(
                full_at,
                next,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return true,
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
        (0..).take_while(|_| bucket.try_consume_at(now)).count() as u32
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
            assert!(bucket.try_consume_at(0));
            // Try every millisecond for ten minutes.
            let allowed = (1..=600_000)
                .filter(|ms| bucket.try_consume_at(ms * SECOND / 1000))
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
        assert!(bucket.try_consume_at(0));
        assert!(!bucket.try_consume_at(2 * SECOND - 1));
        assert!(bucket.try_consume_at(2 * SECOND));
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
        assert!(bucket.try_consume());
        std::thread::sleep(std::time::Duration::from_millis(11));
        assert!(bucket.try_consume());
    }

    #[test]
    fn a_limit_of_zero_allows_nothing() {
        for (rpm, burst) in [(0, 0), (0, 5), (60, 0)] {
            assert_eq!(drain(&TokenBucket::new(rpm, burst), SECOND), 0);
        }
    }

    #[test]
    fn the_largest_limits_do_not_overflow() {
        assert!(TokenBucket::new(1, u32::MAX).try_consume_at(SECOND));
        assert!(TokenBucket::new(u32::MAX, u32::MAX).try_consume_at(SECOND));
    }
}
