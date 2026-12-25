use anyhow::{Context, bail};
use jsonwebtoken::Algorithm;
use serde::{Deserialize, Deserializer, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::env;
use std::path::Path;

/// The provider-facing slice of the configuration lives in `ferrox-providers`
/// so adapters can be built without depending on the gateway. Re-exported here
/// so `config::ProviderConfig` and friends keep resolving across the crate.
///
/// The full set is re-exported to keep every pre-extraction `config::*` path
/// valid; `ferrox` is a binary, so the ones it happens not to reference itself
/// (or references only from tests) would otherwise read as unused.
#[allow(unused_imports)]
pub use ferrox_providers::config::{
    AwsAssumeRoleConfig, AwsAuthConfig, AwsConfig, CircuitBreakerConfig, DefaultsConfig,
    ProviderConfig, ProviderType, ResponsesMode, RetryConfig, TimeoutsConfig,
};

// ── Sub-configs ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerConfig {
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(
        default = "default_port",
        deserialize_with = "deserialize_u16_or_string"
    )]
    pub port: u16,
    #[serde(default)]
    pub timeouts: TimeoutsConfig,
    #[serde(default = "default_graceful_shutdown_timeout_secs")]
    pub graceful_shutdown_timeout_secs: u64,
    #[serde(
        default = "default_max_request_body_bytes",
        deserialize_with = "deserialize_usize_or_string"
    )]
    pub max_request_body_bytes: usize,
}

fn default_host() -> String {
    "0.0.0.0".to_string()
}
fn default_port() -> u16 {
    8080
}
fn default_graceful_shutdown_timeout_secs() -> u64 {
    30
}
/// 32 MiB: room for several inline base64 images plus long conversation
/// context, in line with what upstream providers accept for multimodal input.
fn default_max_request_body_bytes() -> usize {
    32 * 1024 * 1024
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            timeouts: TimeoutsConfig::default(),
            graceful_shutdown_timeout_secs: default_graceful_shutdown_timeout_secs(),
            max_request_body_bytes: default_max_request_body_bytes(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetricsConfig {
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_metrics_path")]
    pub path: String,
}

fn default_true() -> bool {
    true
}
fn default_metrics_path() -> String {
    "/metrics".to_string()
}

impl Default for MetricsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            path: default_metrics_path(),
        }
    }
}

/// Accepts both a YAML integer and a string representation of one.
/// This is needed because env-var interpolation always produces a string, e.g.
/// `port: "${FERROX_PORT:-8080}"` becomes the string `"8080"` after substitution.
fn deserialize_u16_or_string<'de, D>(de: D) -> Result<u16, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum U16OrString {
        Int(u16),
        Str(String),
    }
    match U16OrString::deserialize(de)? {
        U16OrString::Int(n) => Ok(n),
        U16OrString::Str(s) => s.trim().parse::<u16>().map_err(|_| {
            serde::de::Error::custom(format!("expected a port number (0–65535), got \"{s}\""))
        }),
    }
}

/// Accepts both a YAML integer and a string representation of one, so sizes
/// can come from env-var interpolation, e.g.
/// `max_request_body_bytes: "${FERROX_MAX_REQUEST_BODY_BYTES:-33554432}"`.
fn deserialize_usize_or_string<'de, D>(de: D) -> Result<usize, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum UsizeOrString {
        Int(usize),
        Str(String),
    }
    match UsizeOrString::deserialize(de)? {
        UsizeOrString::Int(n) => Ok(n),
        UsizeOrString::Str(s) => s.trim().parse::<usize>().map_err(|_| {
            serde::de::Error::custom(format!("expected a non-negative byte count, got \"{s}\""))
        }),
    }
}

/// Accepts both a YAML boolean (`true`/`false`) and the strings `"true"`/`"false"`.
/// This is needed because env-var interpolation always produces a string, e.g.
/// `enabled: "${OTEL_ENABLED:-false}"` becomes the string `"false"` after substitution.
fn deserialize_bool_or_string<'de, D>(de: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum BoolOrString {
        Bool(bool),
        Str(String),
    }
    match BoolOrString::deserialize(de)? {
        BoolOrString::Bool(b) => Ok(b),
        BoolOrString::Str(s) => match s.trim() {
            "true" | "1" | "yes" => Ok(true),
            "false" | "0" | "no" | "" => Ok(false),
            other => Err(serde::de::Error::custom(format!(
                "expected boolean or \"true\"/\"false\", got \"{other}\""
            ))),
        },
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TracingConfig {
    #[serde(default, deserialize_with = "deserialize_bool_or_string")]
    pub enabled: bool,
    #[serde(default = "default_otlp_endpoint")]
    pub otlp_endpoint: String,
    #[serde(default = "default_service_name")]
    pub service_name: String,
    #[serde(default = "default_service_version")]
    pub service_version: String,
    #[serde(default = "default_sample_rate")]
    pub sample_rate: f64,
}

fn default_otlp_endpoint() -> String {
    "http://otel-collector:4317".to_string()
}
fn default_service_name() -> String {
    "ferrox".to_string()
}
fn default_service_version() -> String {
    "0.1.0".to_string()
}
fn default_sample_rate() -> f64 {
    1.0
}

impl Default for TracingConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            otlp_endpoint: default_otlp_endpoint(),
            service_name: default_service_name(),
            service_version: default_service_version(),
            sample_rate: default_sample_rate(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TelemetryConfig {
    #[serde(default = "default_log_level")]
    pub log_level: String,
    #[serde(default = "default_log_format")]
    pub log_format: String,
    #[serde(default)]
    pub metrics: MetricsConfig,
    #[serde(default)]
    pub tracing: TracingConfig,
}

fn default_log_level() -> String {
    "info".to_string()
}
fn default_log_format() -> String {
    "text".to_string()
}

impl Default for TelemetryConfig {
    fn default() -> Self {
        Self {
            log_level: default_log_level(),
            log_format: default_log_format(),
            metrics: MetricsConfig::default(),
            tracing: TracingConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum RoutingStrategy {
    RoundRobin,
    Weighted,
    Failover,
    Random,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TargetConfig {
    pub provider: String,
    pub model_id: String,
    pub weight: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoutingConfig {
    pub strategy: RoutingStrategy,
    pub targets: Vec<TargetConfig>,
    #[serde(default)]
    pub fallback: Vec<TargetConfig>,
}

/// A model alias is resolved either statically (`routing`) or by a classifier
/// that picks one of several statically routed aliases (`classifier`).
/// Exactly one of the two must be set; `validate()` enforces it so the error
/// can name the alias.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelConfig {
    pub alias: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub routing: Option<RoutingConfig>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub classifier: Option<ClassifiedAliasConfig>,
}

/// The `classifier` form of a model alias: which classifier decides, the
/// tiers it may choose between, and where the request goes when it cannot
/// decide.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClassifiedAliasConfig {
    /// Id of an entry in the top-level `classifiers` list.
    #[serde(rename = "use")]
    pub classifier: String,
    /// Tier name → the statically routed alias that serves it.
    pub tiers: BTreeMap<String, TierConfig>,
    /// Statically routed alias used whenever the classifier gives no usable
    /// answer (error, timeout, low confidence).
    pub fallback_alias: String,
    /// Answers below this confidence go to `fallback_alias`. 0 accepts all.
    #[serde(default)]
    pub confidence_threshold: f64,
    /// When true the classifier runs and its choice is recorded, but the
    /// request is still served by `fallback_alias`.
    #[serde(default)]
    pub shadow: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TierConfig {
    /// Statically routed alias that serves requests classified into this tier.
    pub alias: String,
    /// Plain-language description of when this tier applies; shown to the
    /// classifier as the option's description.
    pub when: String,
}

// ── Classifiers ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ClassifierType {
    Jev,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ClassifierConfig {
    /// Unique id; a classified alias refers to it with `use`.
    pub id: String,
    #[serde(rename = "type")]
    pub classifier_type: ClassifierType,
    pub api_key: String,
    #[serde(default = "default_classifier_model")]
    pub model: String,
    #[serde(default = "default_classifier_base_url")]
    pub base_url: String,
    #[serde(default = "default_classifier_timeout_ms")]
    pub timeout_ms: u64,
    /// Breaker around the classifier itself. Falls back to
    /// `defaults.circuit_breaker` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub circuit_breaker: Option<CircuitBreakerConfig>,
    /// Upper bound on the request text sent to the classifier.
    #[serde(default = "default_classifier_max_input_chars")]
    pub max_input_chars: usize,
    /// How long a decision is reused for an identical input. 0 disables the
    /// cache.
    #[serde(default = "default_classifier_cache_ttl_secs")]
    pub cache_ttl_secs: u64,
    #[serde(default = "default_classifier_cache_max_entries")]
    pub cache_max_entries: usize,
}

fn default_classifier_model() -> String {
    "jev-latest".to_string()
}
fn default_classifier_base_url() -> String {
    "https://api.typesafe.ai".to_string()
}
fn default_classifier_timeout_ms() -> u64 {
    500
}
fn default_classifier_max_input_chars() -> usize {
    8000
}
fn default_classifier_cache_ttl_secs() -> u64 {
    300
}
fn default_classifier_cache_max_entries() -> usize {
    10_000
}

impl std::fmt::Debug for ClassifierConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClassifierConfig")
            .field("id", &self.id)
            .field("classifier_type", &self.classifier_type)
            .field("api_key", &"[REDACTED]")
            .field("model", &self.model)
            .field("base_url", &self.base_url)
            .field("timeout_ms", &self.timeout_ms)
            .field("circuit_breaker", &self.circuit_breaker)
            .field("max_input_chars", &self.max_input_chars)
            .field("cache_ttl_secs", &self.cache_ttl_secs)
            .field("cache_max_entries", &self.cache_max_entries)
            .finish()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RateLimitConfig {
    pub requests_per_minute: u32,
    pub burst: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VirtualKeyConfig {
    pub key: String,
    pub name: String,
    pub description: Option<String>,
    #[serde(default)]
    pub allowed_models: Vec<String>,
    pub rate_limit: Option<RateLimitConfig>,
}

// ── Rate limiting backend config ─────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize, Default, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum RateLimitBackendType {
    #[default]
    Memory,
    Redis,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RateLimitingConfig {
    #[serde(default)]
    pub backend: RateLimitBackendType,
    /// Redis URL — required when `backend: redis`
    pub redis_url: Option<String>,
    #[serde(default = "default_redis_key_prefix")]
    pub redis_key_prefix: String,
    #[serde(default = "default_redis_pool_size")]
    pub redis_pool_size: usize,
    /// When true, rate limiting failures (e.g. Redis unavailable) allow the request through.
    /// Default: true
    #[serde(default = "default_true")]
    pub redis_fail_open: bool,
}

fn default_redis_key_prefix() -> String {
    "ferrox:rl:".to_string()
}
fn default_redis_pool_size() -> usize {
    10
}

impl Default for RateLimitingConfig {
    fn default() -> Self {
        Self {
            backend: RateLimitBackendType::Memory,
            redis_url: None,
            redis_key_prefix: default_redis_key_prefix(),
            redis_pool_size: default_redis_pool_size(),
            redis_fail_open: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrustedIssuerConfig {
    pub issuer: String,
    pub jwks_uri: String,
    #[serde(default)]
    pub audience: Option<String>,
    /// Allowed signature algorithms. Without them, the issuer's keys decide.
    #[serde(default)]
    pub algorithms: Option<Vec<Algorithm>>,
    /// Whether the limits in the issuer's tokens are used as they are. If not,
    /// `policy` applies. Not set means `true`, with a warning at startup.
    #[serde(default)]
    pub trust_claims: Option<bool>,
    #[serde(default)]
    pub policy: Option<IssuerPolicyConfig>,
}

impl TrustedIssuerConfig {
    pub fn allows_algorithm(&self, algorithm: Algorithm) -> bool {
        match &self.algorithms {
            Some(allowed) => allowed.contains(&algorithm),
            None => self.trust_claims != Some(false) || !is_shared_secret(algorithm),
        }
    }
}

fn is_shared_secret(algorithm: Algorithm) -> bool {
    matches!(
        algorithm,
        Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512
    )
}

/// The limits of an issuer whose own claims are not trusted. The `default_*`
/// values apply when a token has no such claim, the `max_*` values when it asks
/// for more. An unknown field is an error, since a misspelled limit would
/// otherwise be left out without a word.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IssuerPolicyConfig {
    pub allowed_models: Vec<String>,
    pub default_rate_limit: RateLimitConfig,
    /// Same as `default_rate_limit` if not set.
    #[serde(default)]
    pub max_rate_limit: Option<RateLimitConfig>,
    #[serde(default)]
    pub default_token_budget: Option<i64>,
    /// Same as `default_token_budget` if not set.
    #[serde(default)]
    pub max_token_budget: Option<i64>,
    #[serde(default)]
    pub budget_period: Option<BudgetPeriodName>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BudgetPeriodName {
    Daily,
    Monthly,
}

// ── Top-level config ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub telemetry: TelemetryConfig,
    #[serde(default)]
    pub defaults: DefaultsConfig,
    pub providers: Vec<ProviderConfig>,
    /// Classifiers that classified aliases (`models[].classifier`) refer to.
    #[serde(default)]
    pub classifiers: Vec<ClassifierConfig>,
    pub models: Vec<ModelConfig>,
    #[serde(default)]
    pub virtual_keys: Vec<VirtualKeyConfig>,
    #[serde(default)]
    pub trusted_issuers: Vec<TrustedIssuerConfig>,
    #[serde(default = "default_jwks_cache_ttl_secs")]
    pub jwks_cache_ttl_secs: u64,
    #[serde(default)]
    pub rate_limiting: RateLimitingConfig,
    /// PostgreSQL connection URL for persisting per-request token usage.
    /// When set, the gateway writes usage records to the `usage_log` table
    /// (shared with ferrox-cp) via an async batched writer.
    /// When absent, usage recording is silently disabled.
    #[serde(default)]
    pub usage_database_url: Option<String>,
    /// Webhook endpoints that receive async push notifications for events
    /// like token usage.  Each endpoint is called via HTTP POST with a
    /// JSON payload and Bearer token authentication.
    #[serde(default)]
    pub event_endpoints: Vec<EventEndpointConfig>,
}

#[derive(Clone, Serialize, Deserialize)]
pub struct EventEndpointConfig {
    /// Unique name for this endpoint (used in logs and metrics).
    pub name: String,
    /// HTTP(S) URL to POST events to.
    pub url: String,
    /// Bearer token for authenticating outgoing webhook requests.
    pub token: String,
    /// Event types this endpoint subscribes to (e.g., `["token_usage"]`).
    pub events: Vec<String>,
}

impl std::fmt::Debug for EventEndpointConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EventEndpointConfig")
            .field("name", &self.name)
            .field("url", &self.url)
            .field("token", &"[REDACTED]")
            .field("events", &self.events)
            .finish()
    }
}

fn default_jwks_cache_ttl_secs() -> u64 {
    300
}

// ── Loading ──────────────────────────────────────────────────────────────────

pub fn load_config_from(path: &str) -> Result<Config, anyhow::Error> {
    tracing::debug!(path = %path, "Loading config");

    let raw = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read config file: {path}"))?;

    parse_config(&raw).with_context(|| format!("Failed to load config from {path}"))
}

fn parse_config(raw: &str) -> Result<Config, anyhow::Error> {
    // Parse YAML into a Value tree first
    let mut value: serde_yaml::Value =
        serde_yaml::from_str(raw).with_context(|| "Failed to parse YAML")?;

    // Interpolate env vars in string leaves (safe — no re-parsing)
    interpolate_yaml(&mut value).with_context(|| "Environment variable interpolation failed")?;

    // Deserialize into Config
    let config: Config =
        serde_yaml::from_value(value).with_context(|| "Failed to deserialize config")?;

    validate(&config)?;

    Ok(config)
}

/// Interpolate `${VAR}` and `${VAR:-default}` in all string leaves of a YAML value tree.
/// Operates on the already-parsed Value — never re-parses YAML, so injected values are safe.
fn interpolate_yaml(value: &mut serde_yaml::Value) -> Result<(), anyhow::Error> {
    match value {
        serde_yaml::Value::String(s) => {
            *s = interpolate_env(s)?;
        }
        serde_yaml::Value::Mapping(map) => {
            for v in map.values_mut() {
                interpolate_yaml(v)?;
            }
        }
        serde_yaml::Value::Sequence(seq) => {
            for v in seq.iter_mut() {
                interpolate_yaml(v)?;
            }
        }
        _ => {}
    }
    Ok(())
}

/// Replace all `${VAR}` and `${VAR:-default}` occurrences in `s`.
pub(crate) fn interpolate_env(s: &str) -> Result<String, anyhow::Error> {
    interpolate_env_with(s, |k| env::var(k))
}

fn interpolate_env_with<F>(s: &str, lookup: F) -> Result<String, anyhow::Error>
where
    F: Fn(&str) -> Result<String, env::VarError>,
{
    let mut result = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();

    while let Some(c) = chars.next() {
        if c == '$' && chars.peek() == Some(&'{') {
            chars.next(); // consume '{'
            let mut expr = String::new();
            let mut closed = false;
            for ch in chars.by_ref() {
                if ch == '}' {
                    closed = true;
                    break;
                }
                expr.push(ch);
            }
            if !closed {
                bail!("Unclosed env var reference: ${{{expr}");
            }
            let interpolated = if let Some(pos) = expr.find(":-") {
                let var_name = &expr[..pos];
                let default_val = &expr[pos + 2..];
                lookup(var_name).unwrap_or_else(|_| default_val.to_string())
            } else {
                lookup(&expr)
                    .with_context(|| format!("Required environment variable '{expr}' is not set"))?
            };
            result.push_str(&interpolated);
        } else {
            result.push(c);
        }
    }

    Ok(result)
}

pub(crate) fn validate(config: &Config) -> Result<(), anyhow::Error> {
    let provider_names = unique_names(
        config.providers.iter().map(|p| p.name.as_str()),
        "provider name",
    )?;
    let model_aliases = unique_names(
        config.models.iter().map(|m| m.alias.as_str()),
        "model alias",
    )?;
    unique_names(
        config.virtual_keys.iter().map(|k| k.name.as_str()),
        "virtual key name",
    )?;
    validate_rate_limiting(config)?;
    validate_metrics_path(config)?;
    let classifier_ids = unique_names(
        config.classifiers.iter().map(|c| c.id.as_str()),
        "classifier id",
    )?;
    let static_aliases = validate_alias_kinds(config)?;
    validate_model_routing(config, &provider_names)?;
    validate_classified_aliases(config, &model_aliases, &static_aliases, &classifier_ids)?;
    validate_native_responses(config)?;
    validate_aws_auth(config)?;
    validate_federation(config)?;
    validate_trusted_issuers(config)?;
    reject_unenforced_policies(config)?;
    Ok(())
}

/// Collects `names` into a set, failing on the first duplicate.
fn unique_names<'a>(
    names: impl Iterator<Item = &'a str>,
    what: &str,
) -> Result<HashSet<&'a str>, anyhow::Error> {
    let mut seen = HashSet::new();
    for name in names {
        if !seen.insert(name) {
            bail!("Duplicate {what}: '{name}'");
        }
    }
    Ok(seen)
}

fn validate_trusted_issuers(config: &Config) -> Result<(), anyhow::Error> {
    unique_names(
        config.trusted_issuers.iter().map(|i| i.issuer.as_str()),
        "trusted issuer",
    )?;
    let has_redis = config.rate_limiting.backend == RateLimitBackendType::Redis;
    for issuer in &config.trusted_issuers {
        validate_trusted_issuer(issuer, has_redis)
            .with_context(|| format!("Trusted issuer '{}'", issuer.issuer))?;
    }
    Ok(())
}

fn validate_trusted_issuer(
    issuer: &TrustedIssuerConfig,
    has_redis: bool,
) -> Result<(), anyhow::Error> {
    if let Some(algorithms) = &issuer.algorithms {
        if algorithms.is_empty() {
            bail!("algorithms must not be empty");
        }
        if algorithms.iter().copied().any(is_shared_secret) {
            bail!("algorithms must not contain HS256, HS384 or HS512");
        }
    }
    match (issuer.trust_claims, &issuer.policy) {
        (Some(false), Some(policy)) => {
            if issuer.audience.as_deref().is_none_or(str::is_empty) {
                bail!("audience is required when trust_claims is false");
            }
            validate_issuer_policy(policy, has_redis)
        }
        (Some(false), None) => bail!("policy is required when trust_claims is false"),
        (_, Some(_)) => bail!("policy has no effect unless trust_claims is false"),
        (_, None) => Ok(()),
    }
}

fn validate_issuer_policy(
    policy: &IssuerPolicyConfig,
    has_redis: bool,
) -> Result<(), anyhow::Error> {
    if policy.allowed_models.is_empty() {
        bail!("policy.allowed_models must not be empty");
    }
    let default = &policy.default_rate_limit;
    if let Some(max) = &policy.max_rate_limit
        && (max.requests_per_minute < default.requests_per_minute || max.burst < default.burst)
    {
        bail!("policy.max_rate_limit must not be below default_rate_limit");
    }

    let Some(budget) = policy.default_token_budget else {
        if policy.max_token_budget.is_some() || policy.budget_period.is_some() {
            bail!("policy.default_token_budget is required to set a budget");
        }
        return Ok(());
    };
    if budget < 0 {
        bail!("policy.default_token_budget must not be negative");
    }
    if policy.max_token_budget.is_some_and(|max| max < budget) {
        bail!("policy.max_token_budget must not be below default_token_budget");
    }
    if policy.budget_period.is_none() {
        bail!("policy.budget_period is required with a budget");
    }
    if !has_redis {
        bail!("policy.default_token_budget needs rate_limiting.backend 'redis' to be enforced");
    }
    Ok(())
}

/// The gateway doesn't apply issuer policies yet. Starting with one would leave
/// the issuer without the limits that its operator expects.
fn reject_unenforced_policies(config: &Config) -> Result<(), anyhow::Error> {
    if let Some(issuer) = config
        .trusted_issuers
        .iter()
        .find(|i| i.trust_claims == Some(false))
    {
        bail!(
            "Trusted issuer '{}': trust_claims: false is not supported yet",
            issuer.issuer
        );
    }
    Ok(())
}

fn validate_rate_limiting(config: &Config) -> Result<(), anyhow::Error> {
    if config.rate_limiting.backend == RateLimitBackendType::Redis
        && config.rate_limiting.redis_url.is_none()
    {
        bail!("rate_limiting.backend is 'redis' but redis_url is not set");
    }
    Ok(())
}

/// The metrics route path is mounted verbatim on the router, and axum panics
/// at startup on a path that doesn't start with '/'. Fail here with a clear
/// message instead.
fn validate_metrics_path(config: &Config) -> Result<(), anyhow::Error> {
    if config.telemetry.metrics.enabled && !config.telemetry.metrics.path.starts_with('/') {
        bail!(
            "telemetry.metrics.path must start with '/', got '{}'",
            config.telemetry.metrics.path
        );
    }
    Ok(())
}

/// Every alias is either statically routed or classified, never both.
/// Returns the statically routed aliases.
fn validate_alias_kinds(config: &Config) -> Result<HashSet<&str>, anyhow::Error> {
    let mut static_aliases = HashSet::new();
    for m in &config.models {
        match (&m.routing, &m.classifier) {
            (Some(_), None) => {
                static_aliases.insert(m.alias.as_str());
            }
            (None, Some(_)) => {}
            (Some(_), Some(_)) => bail!(
                "Model '{}' sets both 'routing' and 'classifier'; exactly one is required",
                m.alias
            ),
            (None, None) => bail!(
                "Model '{}' sets neither 'routing' nor 'classifier'; exactly one is required",
                m.alias
            ),
        }
    }
    Ok(static_aliases)
}

fn validate_model_routing(
    config: &Config,
    provider_names: &HashSet<&str>,
) -> Result<(), anyhow::Error> {
    for m in &config.models {
        let Some(routing) = &m.routing else { continue };
        if routing.targets.is_empty() {
            bail!("Model '{}' must have at least one target", m.alias);
        }
        if routing.strategy == RoutingStrategy::Weighted
            && let Some(t) = routing.targets.iter().find(|t| t.weight.is_none())
        {
            bail!(
                "Model '{}' uses weighted strategy but target '{}' has no weight",
                m.alias,
                t.provider
            );
        }
        for t in routing.targets.iter().chain(routing.fallback.iter()) {
            if !provider_names.contains(t.provider.as_str()) {
                bail!(
                    "Model '{}' references unknown provider '{}'",
                    m.alias,
                    t.provider
                );
            }
        }
    }
    Ok(())
}

/// Tiers and the fallback must be statically routed, so a classified alias can
/// never chain or cycle into another.
fn validate_classified_aliases(
    config: &Config,
    model_aliases: &HashSet<&str>,
    static_aliases: &HashSet<&str>,
    classifier_ids: &HashSet<&str>,
) -> Result<(), anyhow::Error> {
    for m in &config.models {
        let Some(classified) = &m.classifier else {
            continue;
        };
        if !classifier_ids.contains(classified.classifier.as_str()) {
            bail!(
                "Model '{}' uses unknown classifier '{}'",
                m.alias,
                classified.classifier
            );
        }
        if classified.tiers.is_empty() {
            bail!("Model '{}' must have at least one classifier tier", m.alias);
        }
        let targets = classified
            .tiers
            .iter()
            .map(|(name, tier)| (format!("tier '{name}'"), tier.alias.as_str()))
            .chain([(
                "fallback_alias".to_string(),
                classified.fallback_alias.as_str(),
            )]);
        for (what, alias) in targets {
            if !model_aliases.contains(alias) {
                bail!(
                    "Model '{}' {what} references unknown alias '{alias}'",
                    m.alias
                );
            }
            if !static_aliases.contains(alias) {
                bail!(
                    "Model '{}' {what} references classified alias '{alias}'; it must be a statically routed alias",
                    m.alias
                );
            }
        }
        // Written so NaN is rejected too.
        if !(0.0..=1.0).contains(&classified.confidence_threshold) {
            bail!(
                "Model '{}' confidence_threshold must be between 0 and 1, got {}",
                m.alias,
                classified.confidence_threshold
            );
        }
    }
    Ok(())
}

/// Native /responses passthrough needs an upstream that speaks the Responses
/// API; only a generic OpenAI-protocol provider can.
fn validate_native_responses(config: &Config) -> Result<(), anyhow::Error> {
    for p in &config.providers {
        if p.responses == ResponsesMode::Native && p.provider_type != ProviderType::OpenAI {
            bail!(
                "Provider '{}': 'responses: native' is only supported for type 'openai'",
                p.name
            );
        }
    }
    Ok(())
}

/// Workload Identity Federation. The Anthropic adapter checks its own block;
/// what it cannot see is a block on another provider type, or another provider
/// using the same file.
fn validate_federation(config: &Config) -> Result<(), anyhow::Error> {
    let mut files: HashMap<&Path, &str> = HashMap::new();
    for p in &config.providers {
        let Some(federation) = &p.federation else {
            continue;
        };
        if p.provider_type != ProviderType::Anthropic {
            bail!(
                "Provider '{}': 'federation' is only supported for type 'anthropic'",
                p.name
            );
        }
        if let Some(other) = files.insert(Path::new(&federation.identity_token_file), &p.name) {
            bail!(
                "Providers '{other}' and '{}' share the identity_token_file '{}'; an identity token can be exchanged only once, so each provider needs its own",
                p.name,
                federation.identity_token_file
            );
        }
    }
    Ok(())
}

/// AWS credential configuration for Bedrock providers.
fn validate_aws_auth(config: &Config) -> Result<(), anyhow::Error> {
    for p in &config.providers {
        let Some(auth) = p.aws.as_ref().and_then(|a| a.auth.as_ref()) else {
            continue;
        };
        let has_static = auth.access_key_id.is_some() || auth.secret_access_key.is_some();
        if auth.access_key_id.is_some() != auth.secret_access_key.is_some() {
            bail!(
                "Provider '{}': aws.auth requires both access_key_id and secret_access_key together",
                p.name
            );
        }
        if has_static && auth.profile.is_some() {
            bail!(
                "Provider '{}': aws.auth sets both static credentials and a profile; use exactly one base source",
                p.name
            );
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── interpolate_env ───────────────────────────────────────────────────────

    fn env_lookup<'a>(
        vars: &'a [(&'a str, &'a str)],
    ) -> impl Fn(&str) -> Result<String, env::VarError> + 'a {
        move |k| {
            vars.iter()
                .find(|(name, _)| *name == k)
                .map(|(_, v)| (*v).to_string())
                .ok_or(env::VarError::NotPresent)
        }
    }

    #[test]
    fn interpolate_env_passthrough_plain_string() {
        let result = interpolate_env_with("hello world", env_lookup(&[])).unwrap();
        assert_eq!(result, "hello world");
    }

    #[test]
    fn interpolate_env_substitutes_set_var() {
        let result = interpolate_env_with(
            "value=${_FERROX_TEST_VAR}",
            env_lookup(&[("_FERROX_TEST_VAR", "hello")]),
        )
        .unwrap();
        assert_eq!(result, "value=hello");
    }

    #[test]
    fn interpolate_env_uses_default_when_var_unset() {
        let result =
            interpolate_env_with("${_FERROX_MISSING_VAR:-default_val}", env_lookup(&[])).unwrap();
        assert_eq!(result, "default_val");
    }

    #[test]
    fn interpolate_env_prefers_set_var_over_default() {
        let result = interpolate_env_with(
            "${_FERROX_SET_VAR:-fallback}",
            env_lookup(&[("_FERROX_SET_VAR", "real")]),
        )
        .unwrap();
        assert_eq!(result, "real");
    }

    #[test]
    fn interpolate_env_error_on_missing_required_var() {
        let result = interpolate_env_with("${_FERROX_REQUIRED_MISSING}", env_lookup(&[]));
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("_FERROX_REQUIRED_MISSING"));
    }

    #[test]
    fn interpolate_env_error_on_unclosed_brace() {
        let result = interpolate_env_with("${UNCLOSED", env_lookup(&[]));
        assert!(result.is_err());
    }

    #[test]
    fn interpolate_env_multiple_refs_in_one_string() {
        let result = interpolate_env_with(
            "${_FERROX_A}-${_FERROX_B}",
            env_lookup(&[("_FERROX_A", "foo"), ("_FERROX_B", "bar")]),
        )
        .unwrap();
        assert_eq!(result, "foo-bar");
    }

    #[test]
    fn interpolate_env_empty_default_is_valid() {
        let result = interpolate_env_with("${_FERROX_EMPTY_DEFAULT:-}", env_lookup(&[])).unwrap();
        assert_eq!(result, "");
    }

    // ── validate ─────────────────────────────────────────────────────────────

    fn minimal_config(provider_name: &str, alias: &str) -> Config {
        Config {
            server: ServerConfig::default(),
            telemetry: TelemetryConfig::default(),
            defaults: DefaultsConfig::default(),
            providers: vec![ProviderConfig {
                name: provider_name.to_string(),
                provider_type: ProviderType::OpenAI,
                api_key: None,
                base_url: None,
                aws: None,
                federation: None,
                timeouts: None,
                circuit_breaker: None,
                responses: Default::default(),
            }],
            models: vec![ModelConfig {
                alias: alias.to_string(),
                classifier: None,
                routing: Some(RoutingConfig {
                    strategy: RoutingStrategy::RoundRobin,
                    targets: vec![TargetConfig {
                        provider: provider_name.to_string(),
                        model_id: "test-model".to_string(),
                        weight: None,
                    }],
                    fallback: vec![],
                }),
            }],
            classifiers: vec![],
            virtual_keys: vec![],
            trusted_issuers: vec![],
            jwks_cache_ttl_secs: default_jwks_cache_ttl_secs(),
            rate_limiting: RateLimitingConfig::default(),
            usage_database_url: None,
            event_endpoints: vec![],
        }
    }

    #[test]
    fn validate_passes_for_minimal_valid_config() {
        let config = minimal_config("openai", "gpt-4");
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn validate_rejects_duplicate_provider_name() {
        let mut config = minimal_config("openai", "gpt-4");
        config.providers.push(ProviderConfig {
            name: "openai".to_string(),
            provider_type: ProviderType::OpenAI,
            api_key: None,
            base_url: None,
            aws: None,
            federation: None,
            timeouts: None,
            circuit_breaker: None,
            responses: Default::default(),
        });
        let err = validate(&config).unwrap_err().to_string();
        assert!(err.contains("Duplicate provider name"));
    }

    #[test]
    fn validate_allows_native_responses_only_on_openai_providers() {
        let mut config = minimal_config("openai", "gpt-4");
        config.providers[0].responses = ResponsesMode::Native;
        assert!(validate(&config).is_ok());

        config.providers[0].provider_type = ProviderType::Glm;
        let err = validate(&config).unwrap_err().to_string();
        assert!(
            err.contains("'responses: native' is only supported"),
            "{err}"
        );
    }

    #[test]
    fn validate_rejects_duplicate_model_alias() {
        let mut config = minimal_config("openai", "gpt-4");
        config.models.push(ModelConfig {
            alias: "gpt-4".to_string(),
            classifier: None,
            routing: Some(RoutingConfig {
                strategy: RoutingStrategy::RoundRobin,
                targets: vec![TargetConfig {
                    provider: "openai".to_string(),
                    model_id: "gpt-4".to_string(),
                    weight: None,
                }],
                fallback: vec![],
            }),
        });
        let err = validate(&config).unwrap_err().to_string();
        assert!(err.contains("Duplicate model alias"));
    }

    #[test]
    fn validate_rejects_duplicate_key_names() {
        let mut config = minimal_config("openai", "gpt-4");
        let key = VirtualKeyConfig {
            key: "sk-1".to_string(),
            name: "mykey".to_string(),
            description: None,
            allowed_models: vec!["*".to_string()],
            rate_limit: None,
        };
        config.virtual_keys.push(key.clone());
        config.virtual_keys.push(key);
        let err = validate(&config).unwrap_err().to_string();
        assert!(err.contains("Duplicate virtual key name"));
    }

    #[test]
    fn validate_rejects_model_with_no_targets() {
        let mut config = minimal_config("openai", "gpt-4");
        config.models[0].routing.as_mut().unwrap().targets.clear();
        let err = validate(&config).unwrap_err().to_string();
        assert!(err.contains("at least one target"));
    }

    #[test]
    fn validate_rejects_metrics_path_without_leading_slash() {
        let mut config = minimal_config("openai", "gpt-4");
        config.telemetry.metrics.path = "metrics".to_string();
        let err = validate(&config).unwrap_err().to_string();
        assert!(err.contains("telemetry.metrics.path must start with '/'"));
    }

    #[test]
    fn validate_ignores_metrics_path_when_disabled() {
        let mut config = minimal_config("openai", "gpt-4");
        config.telemetry.metrics.enabled = false;
        config.telemetry.metrics.path = "not-a-path".to_string();
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn validate_rejects_unknown_provider_reference() {
        let mut config = minimal_config("openai", "gpt-4");
        config.models[0].routing.as_mut().unwrap().targets[0].provider = "nonexistent".to_string();
        let err = validate(&config).unwrap_err().to_string();
        assert!(err.contains("unknown provider"));
    }

    #[test]
    fn validate_rejects_weighted_target_without_weight() {
        let mut config = minimal_config("openai", "gpt-4");
        config.models[0].routing.as_mut().unwrap().strategy = RoutingStrategy::Weighted;
        // target has weight: None — should fail
        let err = validate(&config).unwrap_err().to_string();
        assert!(err.contains("no weight"));
    }

    #[test]
    fn validate_accepts_weighted_targets_with_weights() {
        let mut config = minimal_config("openai", "gpt-4");
        config.models[0].routing.as_mut().unwrap().strategy = RoutingStrategy::Weighted;
        config.models[0].routing.as_mut().unwrap().targets[0].weight = Some(100);
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn validate_checks_fallback_provider_refs_too() {
        let mut config = minimal_config("openai", "gpt-4");
        config.models[0]
            .routing
            .as_mut()
            .unwrap()
            .fallback
            .push(TargetConfig {
                provider: "ghost_provider".to_string(),
                model_id: "some-model".to_string(),
                weight: None,
            });
        let err = validate(&config).unwrap_err().to_string();
        assert!(err.contains("unknown provider"));
    }

    // ── classifiers and classified aliases ───────────────────────────────────

    /// The example from the epic's design comment (#170).
    const CLASSIFIED_YAML: &str = r#"
providers:
  - name: openai
    type: openai
classifiers:
  - id: jev-main
    type: jev
    api_key: "${_FERROX_TEST_TYPESAFE_KEY:-ts-secret}"
    model: jev-latest
    timeout_ms: 500
models:
  - alias: fast
    routing: { strategy: failover, targets: [{ provider: openai, model_id: small }] }
  - alias: smart
    routing: { strategy: failover, targets: [{ provider: openai, model_id: large }] }
  - alias: auto
    classifier:
      use: jev-main
      confidence_threshold: 0.6
      fallback_alias: smart
      tiers:
        simple:  { alias: fast,  when: "Short factual or chat" }
        complex: { alias: smart, when: "Multi-step reasoning or code" }
"#;

    fn classified_config() -> Config {
        parse_config(CLASSIFIED_YAML).unwrap()
    }

    /// The classified alias (`auto`) of [`classified_config`].
    fn auto(config: &mut Config) -> &mut ClassifiedAliasConfig {
        let model = config.models.iter_mut().find(|m| m.alias == "auto");
        model.unwrap().classifier.as_mut().unwrap()
    }

    #[test]
    fn classified_alias_example_loads() {
        let mut config = classified_config();

        let classifier = &config.classifiers[0];
        assert_eq!(classifier.id, "jev-main");
        assert_eq!(classifier.classifier_type, ClassifierType::Jev);
        assert_eq!(classifier.api_key, "ts-secret");
        assert_eq!(classifier.model, "jev-latest");
        assert_eq!(classifier.timeout_ms, 500);

        assert!(config.models[0].classifier.is_none());
        assert!(config.models[2].routing.is_none());
        let auto = auto(&mut config);
        assert_eq!(auto.classifier, "jev-main");
        assert_eq!(auto.fallback_alias, "smart");
        assert_eq!(auto.confidence_threshold, 0.6);
        assert!(!auto.shadow);
        assert_eq!(auto.tiers["simple"].alias, "fast");
        assert_eq!(auto.tiers["complex"].when, "Multi-step reasoning or code");
    }

    #[test]
    fn classifier_defaults_apply_when_only_required_fields_are_set() {
        let classifier: ClassifierConfig =
            serde_yaml::from_str("{ id: c, type: jev, api_key: k }").unwrap();
        assert_eq!(classifier.model, "jev-latest");
        assert_eq!(classifier.base_url, "https://api.typesafe.ai");
        assert_eq!(classifier.timeout_ms, 500);
        assert!(classifier.circuit_breaker.is_none());
        assert_eq!(classifier.max_input_chars, 8000);
        assert_eq!(classifier.cache_ttl_secs, 300);
        assert_eq!(classifier.cache_max_entries, 10_000);

        let classified: ClassifiedAliasConfig = serde_yaml::from_str(
            "{ use: c, fallback_alias: a, tiers: { t: { alias: a, when: w } } }",
        )
        .unwrap();
        assert_eq!(classified.confidence_threshold, 0.0);
        assert!(!classified.shadow);
    }

    #[test]
    fn classifier_type_rejects_unknown_backend() {
        let err = serde_yaml::from_str::<ClassifierConfig>("{ id: c, type: llm, api_key: k }")
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown variant `llm`"), "{err}");
    }

    #[test]
    fn config_without_classifiers_loads_unchanged() {
        let config = parse_config(
            r#"
providers:
  - name: openai
    type: openai
models:
  - alias: gpt-4
    routing:
      strategy: round_robin
      targets: [{ provider: openai, model_id: gpt-4 }]
"#,
        )
        .unwrap();
        assert!(config.classifiers.is_empty());
        assert!(config.models[0].classifier.is_none());
        assert_eq!(
            config.models[0].routing.as_ref().unwrap().targets[0].model_id,
            "gpt-4"
        );
    }

    #[test]
    fn classifier_debug_redacts_api_key() {
        let config = classified_config();
        let debug = format!("{config:?}");
        assert!(!debug.contains("ts-secret"), "{debug}");
        assert!(debug.contains("[REDACTED]"));
        assert!(debug.contains("jev-main"));
    }

    #[test]
    fn validate_rejects_duplicate_classifier_id() {
        let mut config = classified_config();
        config.classifiers.push(config.classifiers[0].clone());
        let err = validate(&config).unwrap_err().to_string();
        assert_eq!(err, "Duplicate classifier id: 'jev-main'");
    }

    #[test]
    fn validate_rejects_alias_with_both_routing_and_classifier() {
        let mut config = classified_config();
        config.models[2].routing = config.models[0].routing.clone();
        let err = validate(&config).unwrap_err().to_string();
        assert!(err.contains("Model 'auto' sets both"), "{err}");
    }

    #[test]
    fn validate_rejects_alias_with_neither_routing_nor_classifier() {
        let mut config = classified_config();
        config.models[2].classifier = None;
        let err = validate(&config).unwrap_err().to_string();
        assert!(err.contains("Model 'auto' sets neither"), "{err}");
    }

    #[test]
    fn validate_rejects_unknown_classifier() {
        let mut config = classified_config();
        auto(&mut config).classifier = "ghost".to_string();
        let err = validate(&config).unwrap_err().to_string();
        assert_eq!(err, "Model 'auto' uses unknown classifier 'ghost'");
    }

    #[test]
    fn validate_rejects_empty_tiers() {
        let mut config = classified_config();
        auto(&mut config).tiers.clear();
        let err = validate(&config).unwrap_err().to_string();
        assert_eq!(err, "Model 'auto' must have at least one classifier tier");
    }

    #[test]
    fn validate_rejects_tier_naming_missing_alias() {
        let mut config = classified_config();
        auto(&mut config).tiers.get_mut("simple").unwrap().alias = "ghost".to_string();
        let err = validate(&config).unwrap_err().to_string();
        assert_eq!(
            err,
            "Model 'auto' tier 'simple' references unknown alias 'ghost'"
        );
    }

    #[test]
    fn validate_rejects_tier_naming_classified_alias() {
        let mut config = classified_config();
        let mut other = config.models[2].clone();
        other.alias = "auto-2".to_string();
        config.models.push(other);
        auto(&mut config).tiers.get_mut("complex").unwrap().alias = "auto-2".to_string();
        let err = validate(&config).unwrap_err().to_string();
        assert!(
            err.starts_with("Model 'auto' tier 'complex' references classified alias 'auto-2'"),
            "{err}"
        );
    }

    #[test]
    fn validate_rejects_tier_naming_its_own_alias() {
        let mut config = classified_config();
        auto(&mut config).tiers.get_mut("simple").unwrap().alias = "auto".to_string();
        let err = validate(&config).unwrap_err().to_string();
        assert!(
            err.starts_with("Model 'auto' tier 'simple' references classified alias 'auto'"),
            "{err}"
        );
    }

    #[test]
    fn validate_rejects_fallback_naming_missing_alias() {
        let mut config = classified_config();
        auto(&mut config).fallback_alias = "ghost".to_string();
        let err = validate(&config).unwrap_err().to_string();
        assert_eq!(
            err,
            "Model 'auto' fallback_alias references unknown alias 'ghost'"
        );
    }

    #[test]
    fn validate_rejects_fallback_naming_classified_alias() {
        let mut config = classified_config();
        auto(&mut config).fallback_alias = "auto".to_string();
        let err = validate(&config).unwrap_err().to_string();
        assert!(
            err.starts_with("Model 'auto' fallback_alias references classified alias 'auto'"),
            "{err}"
        );
    }

    #[test]
    fn validate_rejects_confidence_threshold_outside_unit_range() {
        for bad in [-0.1, 1.1, f64::NAN] {
            let mut config = classified_config();
            auto(&mut config).confidence_threshold = bad;
            let err = validate(&config).unwrap_err().to_string();
            assert!(
                err.starts_with("Model 'auto' confidence_threshold must be between 0 and 1"),
                "{bad}: {err}"
            );
        }
        for ok in [0.0, 1.0] {
            let mut config = classified_config();
            auto(&mut config).confidence_threshold = ok;
            assert!(validate(&config).is_ok(), "{ok}");
        }
    }

    // ── rate_limiting validation ──────────────────────────────────────────────

    #[test]
    fn validate_rejects_redis_backend_without_url() {
        let mut config = minimal_config("openai", "gpt-4");
        config.rate_limiting = RateLimitingConfig {
            backend: RateLimitBackendType::Redis,
            redis_url: None,
            ..RateLimitingConfig::default()
        };
        let err = validate(&config).unwrap_err().to_string();
        assert!(err.contains("redis_url"));
    }

    #[test]
    fn validate_accepts_redis_backend_with_url() {
        let mut config = minimal_config("openai", "gpt-4");
        config.rate_limiting = RateLimitingConfig {
            backend: RateLimitBackendType::Redis,
            redis_url: Some("redis://localhost:6379".to_string()),
            ..RateLimitingConfig::default()
        };
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn validate_accepts_memory_backend_without_url() {
        let config = minimal_config("openai", "gpt-4");
        // default backend is memory, no redis_url needed
        assert!(validate(&config).is_ok());
    }

    #[test]
    fn max_request_body_bytes_accepts_int_string_and_env_default() {
        let parse = |value: &str| {
            parse_config(&format!(
                "server:\n  max_request_body_bytes: {value}\nproviders: []\nmodels: []\n"
            ))
        };
        assert_eq!(
            parse("1048576").unwrap().server.max_request_body_bytes,
            1_048_576
        );
        assert_eq!(
            parse("\"2048\"").unwrap().server.max_request_body_bytes,
            2048
        );
        // Unset var falls back to the inline default.
        assert_eq!(
            parse("\"${FERROX_TEST_UNSET_BODY_LIMIT_VAR:-4096}\"")
                .unwrap()
                .server
                .max_request_body_bytes,
            4096
        );
        assert!(parse("\"lots\"").is_err());
    }

    // ── aws.auth validation ───────────────────────────────────────────────────

    fn config_with_aws_auth(auth: AwsAuthConfig) -> Config {
        let mut config = minimal_config("bedrock", "claude");
        config.providers[0].provider_type = ProviderType::Bedrock;
        config.providers[0].aws = Some(AwsConfig {
            auth: Some(auth),
            ..AwsConfig::default()
        });
        config
    }

    fn federated_provider(name: &str, provider_type: &str, file: &str) -> ProviderConfig {
        serde_json::from_value(serde_json::json!({
            "name": name, "type": provider_type,
            "federation": {"identity_token_file": file, "federation_rule_id": "fdrl_1",
                           "organization_id": "org"}
        }))
        .unwrap()
    }

    #[test]
    fn validate_accepts_federation_on_anthropic_providers() {
        let mut config = minimal_config("p", "m");
        config
            .providers
            .push(federated_provider("a", "anthropic", "/run/a"));
        config
            .providers
            .push(federated_provider("b", "anthropic", "/run/b"));
        validate(&config).unwrap();
    }

    #[test]
    fn validate_rejects_federation_on_other_provider_types() {
        let mut config = minimal_config("p", "m");
        config
            .providers
            .push(federated_provider("g", "gemini", "/run/g"));
        let err = validate(&config).unwrap_err().to_string();
        assert!(err.contains("only supported for type 'anthropic'"), "{err}");
    }

    #[test]
    fn validate_rejects_a_shared_identity_token_file() {
        let mut config = minimal_config("p", "m");
        config
            .providers
            .push(federated_provider("a", "anthropic", "/run/token"));
        config
            .providers
            .push(federated_provider("b", "anthropic", "/run/./token"));
        let err = validate(&config).unwrap_err().to_string();
        assert!(err.contains("'a' and 'b' share"), "{err}");
    }

    #[test]
    fn validate_rejects_aws_access_key_without_secret() {
        let config = config_with_aws_auth(AwsAuthConfig {
            access_key_id: Some("AKIA".to_string()),
            ..AwsAuthConfig::default()
        });
        let err = validate(&config).unwrap_err().to_string();
        assert_eq!(
            err,
            "Provider 'bedrock': aws.auth requires both access_key_id and secret_access_key together"
        );
    }

    #[test]
    fn validate_rejects_aws_static_keys_with_profile() {
        let config = config_with_aws_auth(AwsAuthConfig {
            access_key_id: Some("AKIA".to_string()),
            secret_access_key: Some("secret".to_string()),
            profile: Some("dev".to_string()),
            ..AwsAuthConfig::default()
        });
        let err = validate(&config).unwrap_err().to_string();
        assert_eq!(
            err,
            "Provider 'bedrock': aws.auth sets both static credentials and a profile; use exactly one base source"
        );
    }

    #[test]
    fn validate_accepts_aws_profile_only() {
        let config = config_with_aws_auth(AwsAuthConfig {
            profile: Some("dev".to_string()),
            ..AwsAuthConfig::default()
        });
        assert!(validate(&config).is_ok());
    }

    // ── trusted_issuers validation ────────────────────────────────────────────

    /// A valid issuer with a policy, after the fields in `changes` are set, or
    /// removed if they are null.
    fn issuer_with(changes: serde_json::Value) -> Result<TrustedIssuerConfig, serde_json::Error> {
        fn merge(target: &mut serde_json::Value, changes: serde_json::Value) {
            match changes {
                serde_json::Value::Object(changes) if target.is_object() => {
                    for (key, value) in changes {
                        merge(&mut target[key], value);
                    }
                }
                changes => *target = changes,
            }
        }
        let mut issuer = serde_json::json!({
            "issuer": "https://partner.example.com",
            "jwks_uri": "https://partner.example.com/jwks.json",
            "audience": "ferrox",
            "trust_claims": false,
            "policy": {
                "allowed_models": ["fast"],
                "default_rate_limit": {"requests_per_minute": 60, "burst": 10},
                "max_rate_limit": {"requests_per_minute": 600, "burst": 60},
                "default_token_budget": 1000,
                "max_token_budget": 5000,
                "budget_period": "monthly",
            },
        });
        merge(&mut issuer, changes);
        serde_json::from_value(issuer)
    }

    fn check_issuer(changes: serde_json::Value) -> Result<(), String> {
        let issuer = issuer_with(changes).map_err(|e| e.to_string())?;
        validate_trusted_issuer(&issuer, true).map_err(|e| e.to_string())
    }

    #[test]
    fn issuer_settings_that_are_valid() {
        use serde_json::{Value::Null, json};
        for changes in [
            json!({}),
            json!({"algorithms": ["RS256", "ES256", "EdDSA"]}),
            json!({"policy": {"max_rate_limit": Null, "max_token_budget": Null}}),
            json!({"policy": {"default_token_budget": Null, "max_token_budget": Null, "budget_period": Null}}),
            json!({"trust_claims": true, "policy": Null}),
            json!({"trust_claims": Null, "policy": Null, "audience": Null}),
        ] {
            assert_eq!(check_issuer(changes.clone()), Ok(()), "{changes}");
        }
    }

    #[test]
    fn issuer_settings_that_are_rejected() {
        use serde_json::{Value::Null, json};
        for (changes, error) in [
            (json!({"audience": Null}), "audience is required"),
            (json!({"audience": ""}), "audience is required"),
            (json!({"policy": Null}), "policy is required"),
            (json!({"trust_claims": true}), "policy has no effect"),
            (json!({"trust_claims": Null}), "policy has no effect"),
            (json!({"algorithms": []}), "algorithms must not be empty"),
            (
                json!({"algorithms": ["RS256", "HS256"]}),
                "algorithms must not contain HS256",
            ),
            (json!({"algorithms": ["none"]}), "unknown variant `none`"),
            (
                json!({"policy": {"allowed_models": []}}),
                "policy.allowed_models",
            ),
            (
                json!({"policy": {"allowed_models": Null}}),
                "invalid type: null",
            ),
            (
                json!({"policy": {"default_rate_limit": Null}}),
                "invalid type: null",
            ),
            (
                json!({"policy": {"max_rate_limit": {"requests_per_minute": 59}}}),
                "policy.max_rate_limit",
            ),
            (
                json!({"policy": {"max_rate_limit": {"burst": 9}}}),
                "policy.max_rate_limit",
            ),
            (
                json!({"policy": {"default_token_budget": Null}}),
                "policy.default_token_budget is required",
            ),
            (
                json!({"policy": {"default_token_budget": -1}}),
                "must not be negative",
            ),
            (
                json!({"policy": {"max_token_budget": 999}}),
                "policy.max_token_budget",
            ),
            (
                json!({"policy": {"budget_period": Null}}),
                "policy.budget_period",
            ),
            (
                json!({"policy": {"budget_period": "weekly"}}),
                "unknown variant `weekly`",
            ),
            (
                json!({"policy": {"max_rate_limt": 1}}),
                "unknown field `max_rate_limt`",
            ),
        ] {
            let result = check_issuer(changes.clone());
            assert!(
                result.as_ref().is_err_and(|e| e.contains(error)),
                "{changes}: {result:?}"
            );
        }
    }

    #[test]
    fn an_issuer_budget_needs_redis() {
        let mut config = minimal_config("openai", "gpt-4");
        config.trusted_issuers = vec![issuer_with(serde_json::json!({})).unwrap()];
        let err = format!("{:#}", validate_trusted_issuers(&config).unwrap_err());
        assert!(err.contains("https://partner.example.com"), "{err}");
        assert!(err.contains("redis"), "{err}");

        config.rate_limiting.backend = RateLimitBackendType::Redis;
        assert!(validate_trusted_issuers(&config).is_ok());
    }

    #[test]
    fn validate_rejects_a_repeated_issuer() {
        let mut config = minimal_config("openai", "gpt-4");
        let issuer =
            issuer_with(serde_json::json!({"trust_claims": true, "policy": null})).unwrap();
        config.trusted_issuers = vec![issuer.clone()];
        assert!(validate(&config).is_ok());

        config.trusted_issuers.push(issuer);
        let err = validate(&config).unwrap_err().to_string();
        assert!(err.contains("Duplicate trusted issuer"), "{err}");
    }

    #[test]
    fn validate_rejects_policies_until_they_are_enforced() {
        let mut config = minimal_config("openai", "gpt-4");
        config.rate_limiting.backend = RateLimitBackendType::Redis;
        config.rate_limiting.redis_url = Some("redis://localhost:6379".to_string());
        config.trusted_issuers = vec![issuer_with(serde_json::json!({})).unwrap()];
        let err = validate(&config).unwrap_err().to_string();
        assert!(err.contains("not supported yet"), "{err}");
    }

    #[test]
    fn algorithms_allowed_for_an_issuer() {
        use serde_json::json;
        for (changes, rs256, ps256, hs256) in [
            (json!({"trust_claims": true}), true, true, true),
            (json!({"trust_claims": null}), true, true, true),
            (json!({"trust_claims": false}), true, true, false),
            (
                json!({"trust_claims": true, "algorithms": ["RS256"]}),
                true,
                false,
                false,
            ),
            (
                json!({"trust_claims": false, "algorithms": ["RS256"]}),
                true,
                false,
                false,
            ),
        ] {
            let issuer = issuer_with(changes.clone()).unwrap();
            let allowed = [Algorithm::RS256, Algorithm::PS256, Algorithm::HS256]
                .map(|algorithm| issuer.allows_algorithm(algorithm));
            assert_eq!(allowed, [rs256, ps256, hs256], "{changes}");
        }
    }
}
