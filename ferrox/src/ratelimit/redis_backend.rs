use std::time::Duration;

use async_trait::async_trait;
use deadpool_redis::{Config as PoolConfig, Pool, Runtime};

use crate::config::RateLimitConfig;
use crate::ratelimit::backend::RateLimitBackend;
use crate::telemetry::metrics::{
    RATELIMIT_ALLOWED_TOTAL, RATELIMIT_BACKEND_ERRORS_TOTAL, RATELIMIT_DENIED_TOTAL,
};

/// Token bucket rate limiter backed by Redis, with the same behaviour as the
/// in-memory `TokenBucket`.
///
/// Uses a Lua script (single round-trip) to enforce limits atomically across
/// all gateway replicas sharing the same Redis instance.
///
/// On Redis unavailability, the backend either fails open (allows the request
/// with a warning log) or fails closed, controlled by `fail_open`.
pub struct RedisBackend {
    pool: Pool,
    key_prefix: String,
    fail_open: bool,
}

impl RedisBackend {
    pub fn new(
        redis_url: &str,
        pool_size: usize,
        key_prefix: String,
        fail_open: bool,
    ) -> Result<Self, anyhow::Error> {
        let mut cfg = PoolConfig::from_url(redis_url);
        cfg.pool = Some(deadpool_redis::PoolConfig::new(pool_size));
        let pool = cfg
            .create_pool(Some(Runtime::Tokio1))
            .map_err(|e| anyhow::anyhow!("Failed to create Redis pool: {e}"))?;
        Ok(Self {
            pool,
            key_prefix,
            fail_open,
        })
    }
}

/// Atomic token bucket.
///
/// One token is 60,000,000 units, so that a bucket gains exactly
/// `requests_per_minute` units every microsecond and nothing is rounded.
///
/// The time is Redis's own, so clock differences between gateways don't matter.
///
/// When the limit has changed, tokens used under the old one still count. Those
/// that don't fit the new `burst` are kept in `excess`: they do not hold up
/// requests, but count again under the next limit. See `TokenBucket::with_limit`.
///
/// Returns 0 if the request is allowed, else the milliseconds until one can be.
const TOKEN_BUCKET_LUA: &str = r#"
-- Redis 4 refuses to write after TIME without this. Later versions don't need it.
if redis.replicate_commands then redis.replicate_commands() end

local key   = KEYS[1]
local rpm   = tonumber(ARGV[1])
local burst = tonumber(ARGV[2])
local TOKEN = 60000000

local time = redis.call('TIME')
local now  = tonumber(time[1]) * 1000000 + tonumber(time[2])

local state     = redis.call('HMGET', key, 'used', 'excess', 'at', 'rpm', 'burst')
local used      = tonumber(state[1]) or 0
local excess    = tonumber(state[2]) or 0
local at        = tonumber(state[3]) or now
local old_rpm   = tonumber(state[4]) or rpm
local old_burst = tonumber(state[5]) or burst

local refilled = math.max(0, now - at) * old_rpm
local idle     = math.max(0, refilled - used)
used = math.max(0, used - refilled)

local changed = rpm ~= old_rpm or burst ~= old_burst
if changed then
  local total = used + math.max(0, excess - idle)
  used   = math.min(total, burst * TOKEN)
  excess = total - used
end

-- Units to refill before there is a whole token.
local lacking = used + TOKEN - burst * TOKEN
local allowed = lacking <= 0
if allowed then
  used = used + TOKEN
end

if allowed or changed then
  redis.call('HSET', key,
    'used',   string.format('%.0f', used),
    'excess', string.format('%.0f', excess),
    'at',     string.format('%.0f', now),
    'rpm',    ARGV[1],
    'burst',  ARGV[2])
  -- Once everything is refilled, a missing key means the same.
  local ttl_ms = math.ceil((used + excess) / rpm / 1000)
  redis.call('PEXPIRE', key, string.format('%.0f', math.max(1, ttl_ms)))
end
if allowed then
  return 0
end
return math.ceil(lacking / rpm / 1000)
"#;

#[async_trait]
impl RateLimitBackend for RedisBackend {
    async fn check_and_record(
        &self,
        key: &str,
        limit: &RateLimitConfig,
    ) -> Result<(), Option<Duration>> {
        // A zero limit allows nothing. The key's bucket is left as it is, so
        // that its usage still counts for a token with another limit.
        if limit.requests_per_minute == 0 || limit.burst == 0 {
            RATELIMIT_DENIED_TOTAL.with_label_values(&["redis"]).inc();
            return Err(None);
        }

        // Not `{key}:60`: earlier versions keep a sorted set there.
        let redis_key = format!("{}{}:bucket", self.key_prefix, key);

        let mut conn = match self.pool.get().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, key = %key, "Redis connection failed — rate limit backend unavailable");
                RATELIMIT_BACKEND_ERRORS_TOTAL
                    .with_label_values(&["redis"])
                    .inc();
                if self.fail_open {
                    RATELIMIT_ALLOWED_TOTAL.with_label_values(&["redis"]).inc();
                    return Ok(());
                }
                RATELIMIT_DENIED_TOTAL.with_label_values(&["redis"]).inc();
                return Err(None);
            }
        };

        let script = redis::Script::new(TOKEN_BUCKET_LUA);
        let result: redis::RedisResult<u64> = script
            .key(&redis_key)
            .arg(limit.requests_per_minute)
            .arg(limit.burst)
            .invoke_async(&mut conn)
            .await;

        match result {
            Ok(0) => {
                RATELIMIT_ALLOWED_TOTAL.with_label_values(&["redis"]).inc();
                Ok(())
            }
            Ok(wait_ms) => {
                RATELIMIT_DENIED_TOTAL.with_label_values(&["redis"]).inc();
                Err(Some(Duration::from_millis(wait_ms)))
            }
            Err(e) => {
                tracing::warn!(error = %e, key = %key, "Redis script error — rate limit backend unavailable");
                RATELIMIT_BACKEND_ERRORS_TOTAL
                    .with_label_values(&["redis"])
                    .inc();
                if self.fail_open {
                    RATELIMIT_ALLOWED_TOTAL.with_label_values(&["redis"]).inc();
                    Ok(())
                } else {
                    RATELIMIT_DENIED_TOTAL.with_label_values(&["redis"]).inc();
                    Err(None)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn limit(rpm: u32, burst: u32) -> RateLimitConfig {
        RateLimitConfig {
            requests_per_minute: rpm,
            burst,
        }
    }

    fn backend_with_bad_url(fail_open: bool) -> RedisBackend {
        // Use an unreachable URL — pool creation succeeds (lazy), but get() will fail.
        RedisBackend::new(
            "redis://127.0.0.1:1", // nothing listening on port 1
            1,
            "ferrox:rl:test:".to_string(),
            fail_open,
        )
        .expect("pool creation should not fail eagerly")
    }

    #[tokio::test]
    async fn fail_open_allows_request_when_redis_unreachable() {
        let backend = backend_with_bad_url(true);
        // Connection will fail; fail_open=true → Ok(())
        let result = backend.check_and_record("tenant-a", &limit(60, 10)).await;
        assert!(
            result.is_ok(),
            "fail_open should allow request on connection error"
        );
    }

    #[tokio::test]
    async fn fail_closed_denies_request_when_redis_unreachable() {
        let backend = backend_with_bad_url(false);
        // Connection will fail; fail_open=false → Err(())
        let result = backend.check_and_record("tenant-a", &limit(60, 10)).await;
        assert!(
            result.is_err(),
            "fail_closed should deny request on connection error"
        );
    }

    #[tokio::test]
    async fn fail_open_isolates_different_keys() {
        let backend = backend_with_bad_url(true);
        // Both keys should be independently allowed (fail_open)
        assert!(
            backend
                .check_and_record("key-a", &limit(60, 1))
                .await
                .is_ok()
        );
        assert!(
            backend
                .check_and_record("key-b", &limit(60, 1))
                .await
                .is_ok()
        );
    }

    // ── Tests against a real Redis ───────────────────────────────────────────
    //
    // TEST_REDIS_URL=redis://localhost:6379 \
    //   cargo test -p ferrox redis_backend -- --ignored

    fn test_redis() -> RedisBackend {
        let url = std::env::var("TEST_REDIS_URL").expect("TEST_REDIS_URL must be set");
        let prefix = format!("ferrox:test:{}:", uuid::Uuid::new_v4());
        RedisBackend::new(&url, 16, prefix, false).unwrap()
    }

    /// Requests allowed out of `tries` made at the same time.
    async fn allowed(backend: &RedisBackend, limit: &RateLimitConfig, tries: usize) -> usize {
        let requests = (0..tries).map(|_| backend.check_and_record("key", limit));
        let results = futures::future::join_all(requests).await;
        results.iter().filter(|r| r.is_ok()).count()
    }

    #[tokio::test]
    #[ignore = "needs Redis"]
    async fn simultaneous_requests_are_all_counted() {
        assert_eq!(allowed(&test_redis(), &limit(1, 10), 100).await, 10);
    }

    #[tokio::test]
    #[ignore = "needs Redis"]
    async fn refills_at_the_configured_rate() {
        let backend = test_redis();
        let lim = limit(300, 2); // a token every 200 ms
        assert_eq!(allowed(&backend, &lim, 10).await, 2);
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        assert_eq!(allowed(&backend, &lim, 10).await, 1);
    }

    #[tokio::test]
    #[ignore = "needs Redis"]
    async fn a_zero_limit_allows_nothing_and_keeps_usage() {
        let backend = test_redis();
        assert_eq!(allowed(&backend, &limit(1, 5), 10).await, 5);
        assert_eq!(allowed(&backend, &limit(0, 5), 10).await, 0);
        assert_eq!(allowed(&backend, &limit(5, 0), 10).await, 0);
        assert_eq!(allowed(&backend, &limit(1, 5), 10).await, 0);
    }

    #[tokio::test]
    #[ignore = "needs Redis"]
    async fn the_key_expires_once_the_bucket_is_full() {
        let backend = test_redis();
        assert_eq!(allowed(&backend, &limit(60, 5), 3).await, 3);
        let mut conn = backend.pool.get().await.unwrap();
        let ttl_ms: i64 = redis::cmd("PTTL")
            .arg(format!("{}key:bucket", backend.key_prefix))
            .query_async(&mut conn)
            .await
            .unwrap();
        assert!((2000..=3000).contains(&ttl_ms), "{ttl_ms}");
    }

    /// The script and `TokenBucket` must agree on every request, whatever the
    /// limits and timing.
    #[tokio::test]
    #[ignore = "needs Redis"]
    async fn behaves_like_the_memory_backend() {
        use crate::ratelimit::token_bucket::TokenBucket;
        use rand::{Rng, SeedableRng, rngs::StdRng, seq::SliceRandom};

        // The same script with the time passed in. These rates refill a token
        // in a whole number of milliseconds, so `TokenBucket` is exact too.
        let time = "redis.call('TIME')";
        assert!(TOKEN_BUCKET_LUA.contains(time));
        let script = redis::Script::new(&TOKEN_BUCKET_LUA.replace(time, "{ARGV[3], ARGV[4]}"));
        let limits = [(30, 2), (60, 1), (60, 10), (120, 5), (600, 40), (1, 3)];

        let backend = test_redis();
        let mut conn = backend.pool.get().await.unwrap();
        for seed in 0..20 {
            let mut rng = StdRng::seed_from_u64(seed);
            let key = format!("{}{seed}", backend.key_prefix);
            let (mut rpm, mut burst) = limits[0];
            let mut bucket = TokenBucket::new(rpm, burst);
            let mut now_ms = 0u64;
            for step in 0..300 {
                if rng.gen_bool(0.1) {
                    (rpm, burst) = *limits.choose(&mut rng).unwrap();
                }
                if rng.gen_bool(0.3) {
                    now_ms += rng.gen_range(0..3000);
                }
                let now_ns = now_ms * 1_000_000;
                if !bucket.has_limit(rpm, burst) {
                    bucket = bucket.with_limit_at(rpm, burst, now_ns);
                }
                let want = bucket.try_consume_at(now_ns);
                let got: u64 = script
                    .key(&key)
                    .arg(rpm)
                    .arg(burst)
                    .arg(1_800_000_000 + now_ms / 1000)
                    .arg(now_ms % 1000 * 1000)
                    .invoke_async(&mut conn)
                    .await
                    .unwrap();
                let step = format!("seed {seed}, step {step}: {rpm} rpm, burst {burst}");
                assert_eq!(got == 0, want.is_ok(), "{step}, {now_ms} ms");
                if let Err(wait) = want {
                    // Each side rounds up, the script to a whole millisecond.
                    let wait = wait.expect("a wait");
                    let diff = wait.abs_diff(Duration::from_millis(got));
                    assert!(
                        diff <= Duration::from_millis(1),
                        "{step}: {got} ms, {wait:?}"
                    );
                }
            }
        }
    }
}
