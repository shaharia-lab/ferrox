use std::collections::HashMap;
use std::sync::RwLock;

use async_trait::async_trait;

use crate::config::RateLimitConfig;
use crate::ratelimit::backend::RateLimitBackend;
use crate::ratelimit::token_bucket::TokenBucket;
use crate::telemetry::metrics::{RATELIMIT_ALLOWED_TOTAL, RATELIMIT_DENIED_TOTAL};

/// In-process token bucket rate limiter.
///
/// Each key gets its own `TokenBucket`, created on first use. When a key's limit
/// changes, its bucket takes on the new limit and keeps the usage so far. This is
/// the default backend.
///
/// This backend is per-instance; under horizontal scaling each replica has
/// independent counters. Use the Redis backend for distributed enforcement.
pub struct MemoryBackend {
    buckets: RwLock<HashMap<String, TokenBucket>>,
}

impl MemoryBackend {
    pub fn new() -> Self {
        Self {
            buckets: RwLock::new(HashMap::new()),
        }
    }

    fn try_consume(&self, key: &str, limit: &RateLimitConfig) -> bool {
        let (rpm, burst) = (limit.requests_per_minute, limit.burst);
        // A zero limit allows nothing. The key's bucket is left as it is, so
        // that its usage still counts for a token with another limit.
        if rpm == 0 || burst == 0 {
            return false;
        }

        // Fast path: the bucket exists and has this limit.
        if let Some(bucket) = self.buckets.read().unwrap().get(key)
            && bucket.has_limit(rpm, burst)
        {
            return bucket.try_consume();
        }

        // Slow path: first use of the key, or its limit has changed. Buckets are
        // only used under the lock, so no request is lost while one is replaced.
        let mut map = self.buckets.write().unwrap();
        let bucket = map
            .entry(key.to_string())
            .or_insert_with(|| TokenBucket::new(rpm, burst));
        if !bucket.has_limit(rpm, burst) {
            *bucket = bucket.with_limit(rpm, burst);
        }
        bucket.try_consume()
    }
}

#[async_trait]
impl RateLimitBackend for MemoryBackend {
    async fn check_and_record(&self, key: &str, limit: &RateLimitConfig) -> Result<(), ()> {
        if self.try_consume(key, limit) {
            RATELIMIT_ALLOWED_TOTAL.with_label_values(&["memory"]).inc();
            Ok(())
        } else {
            RATELIMIT_DENIED_TOTAL.with_label_values(&["memory"]).inc();
            Err(())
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

    #[tokio::test]
    async fn allows_up_to_burst() {
        let backend = MemoryBackend::new();
        let lim = limit(60, 3);
        assert!(backend.check_and_record("key", &lim).await.is_ok());
        assert!(backend.check_and_record("key", &lim).await.is_ok());
        assert!(backend.check_and_record("key", &lim).await.is_ok());
        assert!(backend.check_and_record("key", &lim).await.is_err());
    }

    #[tokio::test]
    async fn reuses_bucket_across_calls() {
        let backend = MemoryBackend::new();
        let lim = limit(60, 1);
        assert!(backend.check_and_record("key", &lim).await.is_ok());
        // Bucket exhausted — same bucket is returned on second call
        assert!(backend.check_and_record("key", &lim).await.is_err());
    }

    #[tokio::test]
    async fn isolates_different_keys() {
        let backend = MemoryBackend::new();
        let lim = limit(60, 1);
        // Exhaust key-a
        assert!(backend.check_and_record("key-a", &lim).await.is_ok());
        assert!(backend.check_and_record("key-a", &lim).await.is_err());
        // key-b still has its own fresh bucket
        assert!(backend.check_and_record("key-b", &lim).await.is_ok());
    }

    #[tokio::test]
    async fn zero_rpm_always_denies() {
        let backend = MemoryBackend::new();
        let lim = limit(0, 0);
        assert!(backend.check_and_record("key", &lim).await.is_err());
    }

    #[tokio::test]
    async fn a_changed_limit_applies_without_a_fresh_burst() {
        let backend = MemoryBackend::new();
        let (old, new) = (limit(1, 2), limit(6000, 2)); // new: a token every 10 ms
        assert!(backend.check_and_record("key", &old).await.is_ok());
        assert!(backend.check_and_record("key", &old).await.is_ok());
        assert!(backend.check_and_record("key", &old).await.is_err());
        assert!(backend.check_and_record("key", &new).await.is_err());
        tokio::time::sleep(std::time::Duration::from_millis(15)).await;
        assert!(backend.check_and_record("key", &new).await.is_ok());
    }

    #[tokio::test]
    async fn a_zero_limit_does_not_reset_usage() {
        let backend = MemoryBackend::new();
        let lim = limit(1, 1);
        assert!(backend.check_and_record("key", &lim).await.is_ok());
        for zero in [limit(0, 5), limit(5, 0)] {
            assert!(backend.check_and_record("key", &zero).await.is_err());
        }
        assert!(backend.check_and_record("key", &lim).await.is_err());
    }
}
