use std::time::Duration;

use async_trait::async_trait;

use crate::config::RateLimitConfig;

/// Pluggable rate limit backend.
///
/// Both `memory` and `redis` backends implement this trait. The rest of the
/// gateway is unaware of which backend is active.
#[async_trait]
pub trait RateLimitBackend: Send + Sync {
    /// Returns `Ok(())` if the request is allowed. If it is rate-limited, the
    /// error is the time until a request can succeed, or `None` when that is
    /// unknown or waiting won't help.
    async fn check_and_record(
        &self,
        key: &str,
        limit: &RateLimitConfig,
    ) -> Result<(), Option<Duration>>;
}
