use std::sync::Arc;

use ferrox_jwks::JwksCache;

use crate::budget_enforcer::BudgetEnforcer;
use crate::classifier::RouteResolver;
use crate::config::Config;
use crate::event_dispatcher::EventDispatcher;
use crate::metrics::Metrics;
use crate::providers::ProviderRegistry;
use crate::ratelimit::RateLimitBackend;
use crate::usage_writer::UsageWriter;

#[derive(Clone)]
#[allow(dead_code)] // metrics used in Phase 3 telemetry
pub struct AppState {
    pub config: Arc<Config>,
    pub providers: Arc<ProviderRegistry>,
    /// Resolves a requested model alias to its pool, through a classifier
    /// when the alias is a classified one.
    pub resolver: Arc<RouteResolver>,
    /// Pluggable rate limit backend (memory or Redis).
    /// Handles both virtual-key and JWT per-tenant rate limiting.
    pub rate_limit_backend: Arc<dyn RateLimitBackend>,
    pub metrics: Arc<Metrics>,
    pub ready: Arc<std::sync::atomic::AtomicBool>,
    /// JWKS cache for JWT validation. Populated at startup, refreshed in background.
    pub jwks_cache: Arc<JwksCache>,
    /// Async batched writer for persisting per-request token usage to Postgres.
    pub usage_writer: UsageWriter,
    /// Redis-backed real-time budget enforcement.  No-op when Redis is not configured.
    pub budget_enforcer: Arc<dyn BudgetEnforcer>,
    /// Async webhook dispatcher for pushing events to external systems.
    pub event_dispatcher: EventDispatcher,
}
