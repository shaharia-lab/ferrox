use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use deadpool_redis::Pool;

use crate::budget_period::current_period;

/// Pre-request budget reservation + post-response reconciliation.
///
/// Uses Redis as a fast distributed counter, one per client and
/// [`BudgetPeriod`].
///
/// The reserve-then-reconcile pattern avoids the TOCTOU race:
/// 1. `reserve_tokens`: atomically checks budget AND increments the counter
///    by a pessimistic estimate (request's `max_tokens`).
/// 2. `reconcile_tokens`: after the response, adjusts the counter to reflect
///    actual usage (refunds unused reserved tokens).
///
/// On Redis unavailability, falls back to allowing the request (fail-open),
/// relying on Phase 3's periodic soft enforcement as a safety net.
#[async_trait]
pub trait BudgetEnforcer: Send + Sync {
    /// Atomically check budget and reserve `estimated_tokens`.
    /// Returns `Ok(())` if the reservation succeeds (within budget). If the
    /// budget would be exceeded, the error is the time until it resets, or
    /// `None` when that is unknown or waiting won't help.
    async fn reserve_tokens(
        &self,
        client_id: &str,
        period: &BudgetPeriod,
        budget: i64,
        estimated_tokens: u32,
    ) -> Result<(), Option<Duration>>;

    /// Reconcile the reservation with actual token usage.
    /// If `actual < reserved`, refunds the difference.
    /// If `actual > reserved`, increments by the difference.
    async fn reconcile_tokens(
        &self,
        client_id: &str,
        period: &BudgetPeriod,
        reserved: u32,
        actual: u32,
    );
}

const DAY: Duration = Duration::from_secs(86_400);

/// The period of one request's budget. A reservation keeps it, so that the
/// correction goes to the same counter even if the period ends meanwhile.
#[derive(Debug, Clone)]
pub struct BudgetPeriod {
    /// `daily` or `monthly`.
    name: String,
    /// `None` when the token does not say when its budget started. The counter
    /// then starts with the first request.
    current: Option<CurrentPeriod>,
}

#[derive(Debug, Clone)]
struct CurrentPeriod {
    start: DateTime<Utc>,
    ends_in: Duration,
}

impl BudgetPeriod {
    /// `anchor` is the start of the client's first period, in Unix seconds.
    pub fn new(name: String, anchor: Option<i64>, now: DateTime<Utc>) -> Self {
        let current = anchor
            .and_then(|secs| DateTime::from_timestamp(secs, 0))
            .and_then(|anchor| current_period(anchor, &name, now))
            .and_then(|(start, end)| {
                let ends_in = (end - now).to_std().ok()?;
                Some(CurrentPeriod { start, ends_in })
            });
        Self { name, current }
    }

    fn ends_in(&self) -> Option<Duration> {
        self.current.as_ref().map(|current| current.ends_in)
    }

    /// How long to keep the counter. One with a known period stays a day longer,
    /// for requests that are still running when the period ends.
    fn ttl(&self) -> Duration {
        match (self.ends_in(), self.name.as_str()) {
            (Some(ends_in), _) => ends_in + DAY,
            (None, "monthly") => DAY * 31, // conservative upper bound
            (None, _) => DAY,
        }
    }
}

/// No-op enforcer used when Redis is not configured.
/// Always allows requests — budget enforcement falls back to Phase 3 periodic checks.
pub struct NoopBudgetEnforcer;

#[async_trait]
impl BudgetEnforcer for NoopBudgetEnforcer {
    async fn reserve_tokens(
        &self,
        _client_id: &str,
        _period: &BudgetPeriod,
        _budget: i64,
        _estimated_tokens: u32,
    ) -> Result<(), Option<Duration>> {
        Ok(())
    }

    async fn reconcile_tokens(
        &self,
        _client_id: &str,
        _period: &BudgetPeriod,
        _reserved: u32,
        _actual: u32,
    ) {
    }
}

/// Redis-backed budget enforcer.
pub struct RedisBudgetEnforcer {
    pool: Pool,
    key_prefix: String,
    fail_open: bool,
}

impl RedisBudgetEnforcer {
    pub fn new(pool: Pool, key_prefix: String, fail_open: bool) -> Self {
        Self {
            pool,
            key_prefix,
            fail_open,
        }
    }

    fn key(&self, client_id: &str, period: &BudgetPeriod) -> String {
        let key = format!("{}budget:{client_id}:{}", self.key_prefix, period.name);
        match &period.current {
            Some(current) => format!("{key}:{}", current.start.timestamp()),
            None => key,
        }
    }
}

/// Lua script for atomic budget check + reservation.
/// Checks if current + reserve <= budget; if so, increments and returns 0.
/// If the budget would be exceeded, returns the milliseconds until the counter
/// expires, or -1 if waiting for that won't help.
///
/// A counter without a TTL gets one even when the reservation is rejected. An
/// earlier version of the reconciliation could leave such counters behind, and
/// one that is over budget would otherwise block its client for good.
const RESERVE_LUA: &str = r#"
local key     = KEYS[1]
local reserve = tonumber(ARGV[1])
local budget  = tonumber(ARGV[2])
local ttl     = tonumber(ARGV[3])

local current = tonumber(redis.call('GET', key) or "0")
local allowed = current + reserve <= budget
if allowed then
    redis.call('INCRBY', key, reserve)
end
if redis.call('TTL', key) == -1 then
    redis.call('EXPIRE', key, ttl)
end
if allowed then return 0 end
if reserve > budget then return -1 end
-- PTTL can be 0 just before the key expires, which would mean "allowed".
return math.max(1, redis.call('PTTL', key))
"#;

/// Lua script for reconciliation: adjusts the counter by a delta.
/// delta > 0 means actual > reserved (under-estimated — add more).
/// delta < 0 means actual < reserved (over-estimated — refund).
///
/// If the counter has expired, its period is over and there is nothing to
/// adjust. The script never creates a counter or changes its TTL.
const RECONCILE_LUA: &str = r#"
local key   = KEYS[1]
local delta = tonumber(ARGV[1])

if delta == 0 or redis.call('EXISTS', key) == 0 then return 0 end
local new_val = redis.call('INCRBY', key, delta)
-- Prevent counter from going negative (safety guard). SET would drop the TTL.
if new_val < 0 then
    new_val = redis.call('INCRBY', key, -new_val)
end
return new_val
"#;

#[async_trait]
impl BudgetEnforcer for RedisBudgetEnforcer {
    async fn reserve_tokens(
        &self,
        client_id: &str,
        period: &BudgetPeriod,
        budget: i64,
        estimated_tokens: u32,
    ) -> Result<(), Option<Duration>> {
        let redis_key = self.key(client_id, period);
        let ttl = period.ttl();

        let mut conn = match self.pool.get().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, client_id = %client_id, "Redis unavailable for budget reservation");
                return if self.fail_open { Ok(()) } else { Err(None) };
            }
        };

        let script = redis::Script::new(RESERVE_LUA);
        let result: redis::RedisResult<i64> = script
            .key(&redis_key)
            .arg(estimated_tokens as i64)
            .arg(budget)
            .arg(ttl.as_secs())
            .invoke_async(&mut conn)
            .await;

        match result {
            Ok(0) => Ok(()),
            Ok(wait_ms) => {
                tracing::info!(
                    client_id = %client_id,
                    "budget exhausted — blocking request"
                );
                let expires_in = u64::try_from(wait_ms).ok().map(Duration::from_millis);
                Err(expires_in.map(|expires_in| period.ends_in().unwrap_or(expires_in)))
            }
            Err(e) => {
                tracing::warn!(error = %e, client_id = %client_id, "Redis script error in budget reservation");
                if self.fail_open { Ok(()) } else { Err(None) }
            }
        }
    }

    async fn reconcile_tokens(
        &self,
        client_id: &str,
        period: &BudgetPeriod,
        reserved: u32,
        actual: u32,
    ) {
        let delta = actual as i64 - reserved as i64;
        if delta == 0 {
            return;
        }

        let redis_key = self.key(client_id, period);

        let mut conn = match self.pool.get().await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(error = %e, client_id = %client_id, "Redis unavailable for budget reconciliation");
                return;
            }
        };

        let script = redis::Script::new(RECONCILE_LUA);
        let result: redis::RedisResult<i64> = script
            .key(&redis_key)
            .arg(delta)
            .invoke_async(&mut conn)
            .await;

        match result {
            Ok(new_total) => {
                tracing::debug!(
                    client_id = %client_id,
                    reserved = reserved,
                    actual = actual,
                    delta = delta,
                    new_total = new_total,
                    "reconciled budget counter"
                );
            }
            Err(e) => {
                tracing::warn!(error = %e, client_id = %client_id, "failed to reconcile budget counter");
            }
        }
    }
}

/// Default reservation estimate when `max_tokens` is not provided in the request.
pub const DEFAULT_RESERVE_TOKENS: u32 = 4096;

/// A pre-request budget reservation that refunds itself unless claimed.
///
/// `auth_middleware` creates one per reserved request and carries it as a
/// request extension. A `RequestFinalizer` claims it once the request has been
/// dispatched and reconciles it against actual usage. Every other exit — a
/// 400/403/404, a dispatch failure, a body the extractor rejects, a handler
/// future dropped on client disconnect, a route that never dispatches — drops
/// the last clone unclaimed, and the drop refunds the whole reservation
/// (`reconcile_tokens(reserved, 0)`), spawned on the runtime since `drop`
/// cannot await.
///
/// Cloning is a refcount bump (request extensions must be `Clone`); the
/// claim is a single atomic swap, so exactly one clone ever settles it. Only
/// requests with a budget pay for the allocation.
#[derive(Clone)]
pub struct BudgetReservation(Arc<ReservationInner>);

struct ReservationInner {
    enforcer: Arc<dyn BudgetEnforcer>,
    client_id: String,
    period: BudgetPeriod,
    reserved: u32,
    armed: AtomicBool,
}

/// A claimed reservation: the caller now owes the reconciliation.
pub struct ClaimedReservation {
    pub enforcer: Arc<dyn BudgetEnforcer>,
    pub client_id: String,
    pub period: BudgetPeriod,
    pub reserved: u32,
}

impl BudgetReservation {
    pub fn new(
        enforcer: Arc<dyn BudgetEnforcer>,
        client_id: String,
        period: BudgetPeriod,
        reserved: u32,
    ) -> Self {
        Self(Arc::new(ReservationInner {
            enforcer,
            client_id,
            period,
            reserved,
            armed: AtomicBool::new(true),
        }))
    }

    /// Tokens this reservation holds against the budget.
    pub fn reserved(&self) -> u32 {
        self.0.reserved
    }

    /// Take over settling the reservation. Returns `Some` exactly once across
    /// all clones; after that, dropping the reservation refunds nothing.
    pub fn claim(&self) -> Option<ClaimedReservation> {
        let inner = &self.0;
        inner
            .armed
            .swap(false, Ordering::AcqRel)
            .then(|| ClaimedReservation {
                enforcer: inner.enforcer.clone(),
                client_id: inner.client_id.clone(),
                period: inner.period.clone(),
                reserved: inner.reserved,
            })
    }
}

impl Drop for ReservationInner {
    fn drop(&mut self) {
        if !*self.armed.get_mut() {
            return;
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let enforcer = self.enforcer.clone();
        let client_id = std::mem::take(&mut self.client_id);
        let period = self.period.clone();
        let reserved = self.reserved;
        handle.spawn(async move {
            enforcer
                .reconcile_tokens(&client_id, &period, reserved, 0)
                .await;
        });
    }
}

/// Test double that records every `reconcile_tokens` call.
#[cfg(test)]
#[derive(Default)]
pub(crate) struct RecordingBudget {
    pub(crate) reserves: std::sync::atomic::AtomicUsize,
    pub(crate) calls: std::sync::Mutex<Vec<(String, String, u32, u32)>>,
}

#[cfg(test)]
impl RecordingBudget {
    pub(crate) fn reconciles(&self) -> Vec<(String, String, u32, u32)> {
        self.calls.lock().unwrap().clone()
    }
}

#[cfg(test)]
#[async_trait]
impl BudgetEnforcer for RecordingBudget {
    async fn reserve_tokens(
        &self,
        _: &str,
        _: &BudgetPeriod,
        _: i64,
        _: u32,
    ) -> Result<(), Option<Duration>> {
        self.reserves.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    async fn reconcile_tokens(
        &self,
        client_id: &str,
        period: &BudgetPeriod,
        reserved: u32,
        actual: u32,
    ) {
        self.calls.lock().unwrap().push((
            client_id.to_string(),
            period.name.clone(),
            reserved,
            actual,
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A daily budget of a token without an anchor.
    fn daily() -> BudgetPeriod {
        BudgetPeriod::new("daily".into(), None, Utc::now())
    }

    #[tokio::test]
    async fn noop_enforcer_always_allows() {
        let enforcer = NoopBudgetEnforcer;
        assert!(
            enforcer
                .reserve_tokens("client-1", &daily(), 1000, 500)
                .await
                .is_ok()
        );
        // reconcile should not panic
        enforcer
            .reconcile_tokens("client-1", &daily(), 500, 300)
            .await;
    }

    fn reservation(budget: &Arc<RecordingBudget>) -> BudgetReservation {
        BudgetReservation::new(budget.clone(), "c1".into(), daily(), 4096)
    }

    #[tokio::test]
    async fn unclaimed_reservation_refunds_once_on_last_drop() {
        let budget = Arc::new(RecordingBudget::default());
        let r = reservation(&budget);
        let clone = r.clone();
        drop(r);
        tokio::task::yield_now().await;
        assert!(budget.reconciles().is_empty(), "a clone is still alive");

        drop(clone);
        tokio::task::yield_now().await;
        assert_eq!(
            budget.reconciles(),
            vec![("c1".to_string(), "daily".to_string(), 4096, 0)]
        );
    }

    #[tokio::test]
    async fn claimed_reservation_does_not_refund() {
        let budget = Arc::new(RecordingBudget::default());
        let r = reservation(&budget);
        let claimed = r.clone().claim().expect("first claim");
        assert_eq!(
            (claimed.client_id.as_str(), claimed.period.name.as_str()),
            ("c1", "daily")
        );
        assert_eq!(claimed.reserved, 4096);
        assert!(r.claim().is_none(), "claimed at most once across clones");

        drop(r);
        tokio::task::yield_now().await;
        assert!(budget.reconciles().is_empty());
    }

    #[test]
    fn drop_outside_a_runtime_does_not_panic() {
        let budget = Arc::new(RecordingBudget::default());
        drop(reservation(&budget));
        assert!(budget.reconciles().is_empty());
    }

    fn at(time: &str) -> DateTime<Utc> {
        time.parse().unwrap()
    }

    #[test]
    fn a_period_without_an_anchor_starts_with_the_first_request() {
        let now = Utc::now();
        // Also when the anchor makes no sense.
        for anchor in [None, Some(i64::MAX)] {
            for (name, ttl) in [("daily", DAY), ("monthly", DAY * 31)] {
                let period = BudgetPeriod::new(name.into(), anchor, now);
                assert!(period.current.is_none());
                assert_eq!(period.ttl(), ttl);
            }
        }
    }

    #[test]
    fn a_period_with_an_anchor_ends_at_a_known_time() {
        let anchor = at("2025-01-31T06:00:00Z").timestamp();
        let now = at("2025-03-30T06:00:00Z");
        let period = BudgetPeriod::new("monthly".into(), Some(anchor), now);
        assert_eq!(period.ends_in(), Some(DAY));
        assert_eq!(period.ttl(), DAY * 2);
        let start = period.current.unwrap().start;
        assert_eq!(start, at("2025-02-28T06:00:00Z"));
    }

    // ── Tests against a real Redis ───────────────────────────────────────────
    //
    // TEST_REDIS_URL=redis://localhost:6379 \
    //   cargo test -p ferrox redis_backend -- --ignored

    mod redis_backend_tests {
        use super::*;

        const KEY: &str = "budget:c:daily";

        async fn test_redis() -> (RedisBudgetEnforcer, deadpool_redis::Connection) {
            let url = std::env::var("TEST_REDIS_URL").expect("TEST_REDIS_URL must be set");
            let pool = deadpool_redis::Config::from_url(url)
                .create_pool(Some(deadpool_redis::Runtime::Tokio1))
                .unwrap();
            let conn = pool.get().await.unwrap();
            let prefix = format!("ferrox:test:{}:", uuid::Uuid::new_v4());
            (RedisBudgetEnforcer::new(pool, prefix, false), conn)
        }

        /// The counter and its TTL in seconds; -2 when there is no counter.
        async fn counter(
            budget: &RedisBudgetEnforcer,
            conn: &mut deadpool_redis::Connection,
        ) -> (Option<i64>, i64) {
            let key = format!("{}{KEY}", budget.key_prefix);
            redis::pipe()
                .get(&key)
                .ttl(&key)
                .query_async(conn)
                .await
                .unwrap()
        }

        #[tokio::test]
        #[ignore = "needs Redis"]
        async fn a_correction_adjusts_the_counter_and_keeps_its_ttl() {
            let (budget, mut conn) = test_redis().await;
            // Used more, used less, and a refund larger than the counter.
            for (reserved, actual, want) in [(600, 700, 700), (600, 100, 800), (5000, 0, 0)] {
                assert!(
                    budget
                        .reserve_tokens("c", &daily(), 10_000, 600)
                        .await
                        .is_ok()
                );
                budget
                    .reconcile_tokens("c", &daily(), reserved, actual)
                    .await;
                let (used, ttl) = counter(&budget, &mut conn).await;
                assert_eq!(used, Some(want));
                assert!((86_000..=86_400).contains(&ttl), "{ttl}");
            }
        }

        #[tokio::test]
        #[ignore = "needs Redis"]
        async fn a_correction_after_the_period_creates_no_counter() {
            let (budget, mut conn) = test_redis().await;
            for actual in [0, 1_000_000] {
                budget.reconcile_tokens("c", &daily(), 600, actual).await;
                assert_eq!(counter(&budget, &mut conn).await, (None, -2));
            }
            assert!(
                budget
                    .reserve_tokens("c", &daily(), 1000, 600)
                    .await
                    .is_ok()
            );
        }

        #[tokio::test]
        #[ignore = "needs Redis"]
        async fn a_counter_left_without_a_ttl_gets_one() {
            let (budget, mut conn) = test_redis().await;
            let key = format!("{}{KEY}", budget.key_prefix);
            let set = redis::cmd("SET").arg(&key).arg(5000).to_owned();
            let _: () = set.query_async(&mut conn).await.unwrap();
            assert_eq!(counter(&budget, &mut conn).await, (Some(5000), -1));

            assert!(
                budget
                    .reserve_tokens("c", &daily(), 1000, 600)
                    .await
                    .is_err()
            );
            let (used, ttl) = counter(&budget, &mut conn).await;
            assert_eq!(used, Some(5000));
            assert!((86_000..=86_400).contains(&ttl), "{ttl}");
        }

        #[tokio::test]
        #[ignore = "needs Redis"]
        async fn an_exceeded_budget_tells_when_it_resets() {
            let (budget, _) = test_redis().await;
            assert_eq!(
                budget.reserve_tokens("c", &daily(), 1000, 600).await,
                Ok(())
            );
            let result = budget.reserve_tokens("c", &daily(), 1000, 600).await;
            let wait = result.unwrap_err().expect("a wait");
            assert!(
                wait <= DAY && wait > DAY - Duration::from_secs(60),
                "{wait:?}"
            );
            // The next period would not help: one reservation is over budget.
            let result = budget.reserve_tokens("c", &daily(), 500, 600).await;
            assert_eq!(result, Err(None));
        }

        #[tokio::test]
        #[ignore = "needs Redis"]
        async fn each_period_has_its_own_counter() {
            let (budget, _) = test_redis().await;
            let anchor = Some(at("2025-03-01T00:00:00Z").timestamp());
            let on = |now| BudgetPeriod::new("daily".into(), anchor, at(now));
            let (today, tomorrow) = (on("2025-03-05T23:00:00Z"), on("2025-03-06T00:00:00Z"));

            assert_eq!(budget.reserve_tokens("c", &today, 1000, 600).await, Ok(()));
            // The wait is until the period ends, not until the counter expires.
            let hour = Duration::from_secs(3600);
            let result = budget.reserve_tokens("c", &today, 1000, 600).await;
            assert_eq!(result, Err(Some(hour)));
            assert_eq!(
                budget.reserve_tokens("c", &tomorrow, 1000, 600).await,
                Ok(())
            );

            // Today's request turns out to be large: tomorrow's budget is not touched.
            budget.reconcile_tokens("c", &today, 600, 5000).await;
            assert_eq!(
                budget.reserve_tokens("c", &tomorrow, 1000, 400).await,
                Ok(())
            );

            // A reactivated client has a new anchor, and so a new budget.
            let now = at("2025-03-05T23:00:00Z");
            let reactivated = BudgetPeriod::new("daily".into(), Some(now.timestamp()), now);
            assert_eq!(
                budget.reserve_tokens("c", &reactivated, 1000, 600).await,
                Ok(())
            );
        }
    }
}
