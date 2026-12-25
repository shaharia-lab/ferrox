use std::sync::Arc;

use once_cell::sync::Lazy;
use prometheus::core::{Collector, Desc};
use prometheus::proto::MetricFamily;
use prometheus::{
    CounterVec, GaugeVec, HistogramVec, IntCounter, Opts, TextEncoder, register_counter_vec,
    register_gauge_vec, register_histogram_vec, register_int_counter,
};

use crate::providers::{ProviderAdapter, ProviderRegistry};

// ── Request counters / histograms ─────────────────────────────────────────────

/// Total requests dispatched.
/// Labels: provider, model_alias, model_id, status (HTTP code as string), key_name
pub static REQUESTS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        "ferrox_requests_total",
        "Total number of requests dispatched",
        &["provider", "model_alias", "model_id", "status", "key_name"]
    )
    .expect("register ferrox_requests_total")
});

/// End-to-end request latency in seconds.
/// Labels: provider, model_alias, status
pub static REQUEST_DURATION_SECONDS: Lazy<HistogramVec> = Lazy::new(|| {
    register_histogram_vec!(
        "ferrox_request_duration_seconds",
        "End-to-end request latency in seconds",
        &["provider", "model_alias", "status"],
        vec![
            0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0, 120.0, 300.0
        ]
    )
    .expect("register ferrox_request_duration_seconds")
});

/// Time to first byte / first SSE chunk from provider.
/// Labels: provider, model_alias
pub static TTFB_SECONDS: Lazy<HistogramVec> = Lazy::new(|| {
    register_histogram_vec!(
        "ferrox_ttfb_seconds",
        "Time to first byte from provider in seconds",
        &["provider", "model_alias"],
        vec![0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0, 10.0, 30.0, 60.0]
    )
    .expect("register ferrox_ttfb_seconds")
});

/// Token counts.
/// Labels: provider, model_alias, key_name, type (prompt|completion)
///
/// The `key_name` label enables per-client token usage dashboards and alerting.
/// Cardinality note: this is safe when the number of API clients is bounded
/// (typical for an API gateway). If unbounded client creation is expected,
/// consider dropping this label or using a recording rule.
pub static TOKENS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        "ferrox_tokens_total",
        "Total tokens processed",
        &["provider", "model_alias", "key_name", "type"]
    )
    .expect("register ferrox_tokens_total")
});

/// Currently active SSE streaming connections.
/// Labels: provider, model_alias
pub static ACTIVE_STREAMS: Lazy<GaugeVec> = Lazy::new(|| {
    register_gauge_vec!(
        "ferrox_active_streams",
        "Active SSE streaming connections",
        &["provider", "model_alias"]
    )
    .expect("register ferrox_active_streams")
});

/// Errors by type.
/// Labels: provider, error_type
pub static ERRORS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        "ferrox_errors_total",
        "Errors by type",
        &["provider", "error_type"]
    )
    .expect("register ferrox_errors_total")
});

// ── Circuit breaker ───────────────────────────────────────────────────────────

/// Current circuit breaker state (0=closed, 1=open, 2=half_open).
/// Labels: provider, model_alias
pub static CIRCUIT_BREAKER_STATE: Lazy<GaugeVec> = Lazy::new(|| {
    register_gauge_vec!(
        "ferrox_circuit_breaker_state",
        "Circuit breaker state: 0=closed, 1=open, 2=half_open",
        &["provider", "model_alias"]
    )
    .expect("register ferrox_circuit_breaker_state")
});

/// Total times a circuit breaker transitioned to Open.
/// Labels: provider
pub static CIRCUIT_BREAKER_TRIPS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        "ferrox_circuit_breaker_trips_total",
        "Number of times a circuit breaker opened",
        &["provider"]
    )
    .expect("register ferrox_circuit_breaker_trips_total")
});

// ── Classifier decision cache ─────────────────────────────────────────────────

/// Classified requests routed by a cached classifier answer.
/// Labels: classifier (`classifiers[].id`)
pub static CLASSIFIER_CACHE_HITS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        "ferrox_classifier_cache_hits_total",
        "Classified requests routed by a cached classifier answer",
        &["classifier"]
    )
    .expect("register ferrox_classifier_cache_hits_total")
});

/// Classified requests whose input had no cached classifier answer.
/// Labels: classifier (`classifiers[].id`)
pub static CLASSIFIER_CACHE_MISSES_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        "ferrox_classifier_cache_misses_total",
        "Classified requests whose input had no cached classifier answer",
        &["classifier"]
    )
    .expect("register ferrox_classifier_cache_misses_total")
});

// ── Routing ───────────────────────────────────────────────────────────────────

/// Fallback activations.
/// Labels: model_alias, from_provider, to_provider
pub static FALLBACK_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        "ferrox_fallback_total",
        "Fallback activations",
        &["model_alias", "from_provider", "to_provider"]
    )
    .expect("register ferrox_fallback_total")
});

/// Retry attempts.
/// Labels: provider, model_alias
pub static RETRIES_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        "ferrox_retries_total",
        "Retry attempts",
        &["provider", "model_alias"]
    )
    .expect("register ferrox_retries_total")
});

/// Rate-limited requests (per key name — backwards-compatible label).
/// Labels: key_name
pub static RATE_LIMITED_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        "ferrox_rate_limited_total",
        "Requests rejected by the per-key rate limiter",
        &["key_name"]
    )
    .expect("register ferrox_rate_limited_total")
});

/// Requests allowed by the rate limiter, by backend.
/// Labels: backend (memory | redis)
pub static RATELIMIT_ALLOWED_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        "ferrox_ratelimit_allowed_total",
        "Requests allowed by the rate limit backend",
        &["backend"]
    )
    .expect("register ferrox_ratelimit_allowed_total")
});

/// Requests denied by the rate limiter, by backend.
/// Labels: backend (memory | redis)
pub static RATELIMIT_DENIED_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        "ferrox_ratelimit_denied_total",
        "Requests denied by the rate limit backend",
        &["backend"]
    )
    .expect("register ferrox_ratelimit_denied_total")
});

/// Errors contacting the rate limit backend (Redis unavailable, script error, etc).
/// Labels: backend (redis)
pub static RATELIMIT_BACKEND_ERRORS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        "ferrox_ratelimit_backend_errors_total",
        "Errors contacting the rate limit backend",
        &["backend"]
    )
    .expect("register ferrox_ratelimit_backend_errors_total")
});

/// Usage records that were not saved, because the control plane has no client
/// with their `client_id`.
pub static USAGE_RECORDS_SKIPPED_TOTAL: Lazy<IntCounter> = Lazy::new(|| {
    register_int_counter!(
        "ferrox_usage_records_skipped_total",
        "Usage records not saved because their client does not exist"
    )
    .expect("register ferrox_usage_records_skipped_total")
});

/// Which target was selected by the load balancer.
/// Labels: model_alias, provider, strategy
pub static ROUTING_TARGET_SELECTED: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        "ferrox_routing_target_selected",
        "Load balancer target selections",
        &["model_alias", "provider", "strategy"]
    )
    .expect("register ferrox_routing_target_selected")
});

// ── Classifier ────────────────────────────────────────────────────────────────

/// Routing decisions for requests to a classified alias.
/// Labels: alias (the classified alias requested), tier (the configured tier
/// the classifier named, or `none`), reason (classified | low_confidence |
/// timeout | error | unknown_choice | breaker_open | shadow | opt_out)
///
/// Every label is bounded: `alias` and `tier` come from the config, `reason`
/// is a fixed set. A reason other than `classified` served the alias's
/// `fallback_alias`. A decision made from a cached answer counts like any
/// other.
pub static CLASSIFIER_DECISIONS_TOTAL: Lazy<CounterVec> = Lazy::new(|| {
    register_counter_vec!(
        "ferrox_classifier_decisions_total",
        "Routing decisions for requests to a classified alias",
        &["alias", "tier", "reason"]
    )
    .expect("register ferrox_classifier_decisions_total")
});

/// Time spent waiting for a classifier's answer, timeouts included. Only a
/// call is timed: a cached answer, an opt-out or an open breaker adds no
/// sample.
/// Labels: classifier (`classifiers[].id`)
pub static CLASSIFIER_DURATION_SECONDS: Lazy<HistogramVec> = Lazy::new(|| {
    register_histogram_vec!(
        "ferrox_classifier_duration_seconds",
        "Classifier call latency in seconds",
        &["classifier"],
        vec![0.01, 0.025, 0.05, 0.1, 0.25, 0.5, 1.0, 2.5, 5.0]
    )
    .expect("register ferrox_classifier_duration_seconds")
});

// ── Provider credentials ──────────────────────────────────────────────────────

/// Reports the credentials that providers obtain and renew themselves. The
/// adapters keep the figures, since their crate has no metrics dependency;
/// they are read when the metrics are scraped.
pub struct CredentialCollector {
    providers: Vec<Arc<dyn ProviderAdapter>>,
    descs: Vec<Desc>,
}

impl CredentialCollector {
    /// `None` when no provider has such a credential.
    pub fn new(providers: &ProviderRegistry) -> Option<Self> {
        let providers: Vec<_> = providers
            .values()
            .filter(|p| p.credential_stats().is_some())
            .cloned()
            .collect();
        if providers.is_empty() {
            return None;
        }
        let (exchanges, expiry) = Self::metrics();
        let descs = exchanges
            .desc()
            .into_iter()
            .chain(expiry.desc())
            .cloned()
            .collect();
        Some(Self { providers, descs })
    }

    fn metrics() -> (CounterVec, GaugeVec) {
        (
            CounterVec::new(
                Opts::new(
                    "ferrox_provider_token_exchanges_total",
                    "Exchanges of an identity token for a provider access token",
                ),
                &["provider", "result"],
            )
            .expect("define ferrox_provider_token_exchanges_total"),
            GaugeVec::new(
                Opts::new(
                    "ferrox_provider_token_expiry_timestamp_seconds",
                    "Unix time the current provider access token expires at",
                ),
                &["provider"],
            )
            .expect("define ferrox_provider_token_expiry_timestamp_seconds"),
        )
    }
}

impl Collector for CredentialCollector {
    fn desc(&self) -> Vec<&Desc> {
        self.descs.iter().collect()
    }

    fn collect(&self) -> Vec<MetricFamily> {
        // Built per scrape, so concurrent scrapes cannot count twice.
        let (exchanges, expiry) = Self::metrics();
        for provider in &self.providers {
            let Some(stats) = provider.credential_stats() else {
                continue;
            };
            for (result, count) in stats.exchanges {
                exchanges
                    .with_label_values(&[provider.name(), result])
                    .inc_by(count as f64);
            }
            if let Some(expires_at) = stats.expires_at {
                expiry
                    .with_label_values(&[provider.name()])
                    .set(expires_at as f64);
            }
        }
        let mut families = exchanges.collect();
        // No token obtained yet: no series, rather than an empty family.
        families.extend(
            expiry
                .collect()
                .into_iter()
                .filter(|family| !family.get_metric().is_empty()),
        );
        families
    }
}

// ── Helpers ───────────────────────────────────────────────────────────────────

/// Render all registered metrics in Prometheus text format.
pub fn gather() -> String {
    // Force registration of all statics on first call
    Lazy::force(&REQUESTS_TOTAL);
    Lazy::force(&REQUEST_DURATION_SECONDS);
    Lazy::force(&TTFB_SECONDS);
    Lazy::force(&TOKENS_TOTAL);
    Lazy::force(&ACTIVE_STREAMS);
    Lazy::force(&ERRORS_TOTAL);
    Lazy::force(&CIRCUIT_BREAKER_STATE);
    Lazy::force(&CIRCUIT_BREAKER_TRIPS_TOTAL);
    Lazy::force(&FALLBACK_TOTAL);
    Lazy::force(&RETRIES_TOTAL);
    Lazy::force(&RATE_LIMITED_TOTAL);
    Lazy::force(&ROUTING_TARGET_SELECTED);
    Lazy::force(&RATELIMIT_ALLOWED_TOTAL);
    Lazy::force(&RATELIMIT_DENIED_TOTAL);
    Lazy::force(&RATELIMIT_BACKEND_ERRORS_TOTAL);
    Lazy::force(&CLASSIFIER_DECISIONS_TOTAL);
    Lazy::force(&CLASSIFIER_DURATION_SECONDS);

    let encoder = TextEncoder::new();
    let families = prometheus::gather();
    encoder.encode_to_string(&families).unwrap_or_default()
}

/// Record an observed token usage from a completed request.
///
/// `cache_read` / `cache_write` are the prompt-cache counters. They are recorded
/// only when non-zero, so providers that do not support caching never create the
/// extra time series — cardinality grows only where there is something to see.
pub fn record_tokens(
    provider: &str,
    model_alias: &str,
    key_name: &str,
    prompt: u32,
    completion: u32,
    cache_read: u32,
    cache_write: u32,
) {
    TOKENS_TOTAL
        .with_label_values(&[provider, model_alias, key_name, "prompt"])
        .inc_by(prompt as f64);
    TOKENS_TOTAL
        .with_label_values(&[provider, model_alias, key_name, "completion"])
        .inc_by(completion as f64);
    if cache_read > 0 {
        TOKENS_TOTAL
            .with_label_values(&[provider, model_alias, key_name, "cache_read"])
            .inc_by(cache_read as f64);
    }
    if cache_write > 0 {
        TOKENS_TOTAL
            .with_label_values(&[provider, model_alias, key_name, "cache_write"])
            .inc_by(cache_write as f64);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Current value of a `ferrox_tokens_total` series, or `None` if the series
    /// does not exist at all. The distinction is the point: a zero-valued series
    /// is still cardinality we do not want to create.
    ///
    /// Reads the encoded exposition text rather than the protobuf structs, so
    /// this asserts on exactly what a Prometheus scrape would see.
    fn token_series(provider: &str, token_type: &str) -> Option<f64> {
        let scrape = gather();
        scrape
            .lines()
            .filter(|l| l.starts_with("ferrox_tokens_total{"))
            .find(|l| {
                l.contains(&format!(r#"provider="{provider}""#))
                    && l.contains(&format!(r#"type="{token_type}""#))
            })
            .and_then(|l| l.rsplit(' ').next())
            .and_then(|v| v.parse().ok())
    }

    #[test]
    fn zero_cache_tokens_create_no_series() {
        // Distinct provider label so this test owns its series regardless of
        // what else ran in the same process.
        record_tokens("test-nocache", "alias", "key", 10, 5, 0, 0);

        assert_eq!(token_series("test-nocache", "prompt"), Some(10.0));
        assert_eq!(token_series("test-nocache", "completion"), Some(5.0));
        assert_eq!(
            token_series("test-nocache", "cache_read"),
            None,
            "a non-caching provider must not create a cache_read series"
        );
        assert_eq!(token_series("test-nocache", "cache_write"), None);
    }

    #[test]
    fn non_zero_cache_tokens_increment_their_series() {
        record_tokens("test-cache", "alias", "key", 47, 2, 3968, 100);

        assert_eq!(token_series("test-cache", "prompt"), Some(47.0));
        assert_eq!(token_series("test-cache", "cache_read"), Some(3968.0));
        assert_eq!(token_series("test-cache", "cache_write"), Some(100.0));
    }

    #[test]
    fn cache_read_alone_does_not_create_a_write_series() {
        record_tokens("test-readonly", "alias", "key", 47, 2, 3968, 0);

        assert_eq!(token_series("test-readonly", "cache_read"), Some(3968.0));
        assert_eq!(token_series("test-readonly", "cache_write"), None);
    }

    #[tokio::test]
    async fn self_renewed_credentials_are_reported_per_provider() {
        let providers = |config| async move {
            let config: Vec<crate::config::ProviderConfig> =
                serde_json::from_value(config).unwrap();
            crate::providers::build_registry(&config, &Default::default())
                .await
                .unwrap()
        };
        let static_key = serde_json::json!({"name": "key", "type": "anthropic", "api_key": "k"});
        let federated = serde_json::json!({
            "name": "federated", "type": "anthropic",
            "federation": {"identity_token_file": "/nonexistent",
                           "federation_rule_id": "r", "organization_id": "o"}
        });

        let none = providers(serde_json::json!([static_key])).await;
        assert!(CredentialCollector::new(&none).is_none());

        let both = providers(serde_json::json!([static_key, federated])).await;
        let request = serde_json::from_value(serde_json::json!({
            "model": "m", "messages": []
        }))
        .unwrap();
        assert!(both["federated"].chat(&request, "m").await.is_err());

        let registry = prometheus::Registry::new();
        registry
            .register(Box::new(CredentialCollector::new(&both).unwrap()))
            .unwrap();
        // Scraping twice must not count twice.
        registry.gather();
        let text = TextEncoder::new()
            .encode_to_string(&registry.gather())
            .unwrap();
        assert!(
            text.contains(
                r#"ferrox_provider_token_exchanges_total{provider="federated",result="file_error"} 1"#
            ),
            "{text}"
        );
        assert!(
            text.contains(
                r#"ferrox_provider_token_exchanges_total{provider="federated",result="success"} 0"#
            ),
            "{text}"
        );
        assert!(!text.contains(r#"provider="key""#), "{text}");
        assert!(!text.contains("expiry_timestamp"), "no token yet: {text}");
    }
}
