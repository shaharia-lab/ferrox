use std::collections::{BTreeSet, HashMap};
use std::sync::{Mutex, PoisonError};

use axum::{
    extract::{Request, State},
    http::Method,
    middleware::Next,
    response::Response,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use serde::Deserialize;
use serde::de::IgnoredAny;
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::budget_enforcer::{BudgetPeriod, BudgetReservation};
use crate::config::{IssuerPolicyConfig, RateLimitConfig};
use crate::error::ProxyError;
use crate::issuer_policy::subject_key;
use crate::state::AppState;
use crate::telemetry::metrics::RATE_LIMITED_TOTAL;
use crate::types::RequestContext;

// ── JWT claim structs ─────────────────────────────────────────────────────────

#[derive(Deserialize)]
struct PeekClaims {
    iss: String,
}

#[derive(Deserialize)]
struct FerroxJwtClaims {
    sub: String,
    #[serde(default)]
    ferrox: Option<FerroxCustomClaims>,
    /// The names of the claims that are not used.
    #[serde(flatten)]
    other: HashMap<String, IgnoredAny>,
}

#[derive(Default, Deserialize)]
struct FerroxCustomClaims {
    tenant_id: Option<String>,
    client_id: Option<String>,
    allowed_models: Option<Vec<String>>,
    rate_limit: Option<JwtRateLimitClaims>,
    token_budget: Option<i64>,
    budget_period: Option<String>,
    budget_anchor: Option<i64>,
}

#[derive(Deserialize)]
struct JwtRateLimitClaims {
    requests_per_minute: u32,
    burst: u32,
}

impl From<JwtRateLimitClaims> for RateLimitConfig {
    fn from(claims: JwtRateLimitClaims) -> Self {
        Self {
            requests_per_minute: claims.requests_per_minute,
            burst: claims.burst,
        }
    }
}

// ── Intermediate auth result ──────────────────────────────────────────────────

#[derive(Debug)]
struct AuthOutcome {
    key_name: String,
    /// The `key_name` label in metrics.
    metrics_name: String,
    allowed_models: Vec<String>,
    client_id: Option<uuid::Uuid>,
    /// Names the counter of the used tokens. Without it, there is no budget.
    budget_key: Option<String>,
    token_budget: Option<i64>,
    budget_period: Option<String>,
    budget_anchor: Option<i64>,
}

// ── Middleware ────────────────────────────────────────────────────────────────

pub async fn auth_middleware(
    State(state): State<AppState>,
    mut req: Request,
    next: Next,
) -> Result<Response, ProxyError> {
    let token = extract_bearer_token(&req)?;

    let outcome = if looks_like_jwt(&token) {
        validate_jwt(&token, &state).await?
    } else {
        validate_static_key(&token, &state).await?
    };

    let request_id = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string())
        .unwrap_or_else(|| Uuid::new_v4().to_string());

    // Pre-request budget reservation (Redis-backed, if configured).
    // Reserves a pessimistic token estimate. The reservation travels as its
    // own request extension: the handler's finalizer claims it after dispatch
    // and reconciles actual usage; any other exit drops it and refunds it.
    // Only inference routes (POST) consume tokens, so the model listings
    // behind this middleware (GET, and the HEAD axum serves with it) reserve
    // nothing.
    let consumes_tokens = !matches!(*req.method(), Method::GET | Method::HEAD);
    let mut reservation = None;
    if let (true, Some(budget_key), Some(budget), Some(period)) = (
        consumes_tokens,
        outcome.budget_key,
        outcome.token_budget,
        &outcome.budget_period,
    ) {
        let estimate = crate::budget_enforcer::DEFAULT_RESERVE_TOKENS;
        let period = BudgetPeriod::new(period.clone(), outcome.budget_anchor, chrono::Utc::now());
        if let Err(retry_after) = state
            .budget_enforcer
            .reserve_tokens(&budget_key, &period, budget, estimate)
            .await
        {
            return Err(ProxyError::BudgetExceeded {
                message: format!("Token budget exceeded for '{}'", outcome.key_name),
                retry_after,
            });
        }
        reservation = Some(BudgetReservation::new(
            state.budget_enforcer.clone(),
            budget_key,
            period,
            estimate,
        ));
    }

    let ctx = RequestContext {
        request_id,
        key_name: outcome.key_name,
        metrics_name: outcome.metrics_name,
        allowed_models: outcome.allowed_models,
        client_id: outcome.client_id,
        token_budget: outcome.token_budget,
        budget_period: outcome.budget_period,
        budget_reserved_tokens: reservation.as_ref().map_or(0, BudgetReservation::reserved),
    };

    req.extensions_mut().insert(ctx);
    if let Some(reservation) = reservation {
        req.extensions_mut().insert(reservation);
    }
    Ok(next.run(req).await)
}

// ── Static key path ───────────────────────────────────────────────────────────

async fn validate_static_key(token: &str, state: &AppState) -> Result<AuthOutcome, ProxyError> {
    // Constant-time comparison: a plain `==` on strings returns as soon as two
    // bytes differ, which makes response time depend on how many leading bytes
    // of a guessed key are correct — a byte-at-a-time credential oracle.
    // `ct_eq` also handles unequal lengths without branching on content, so no
    // padding is needed. Same idiom as the control plane's admin-key check in
    // `ferrox-cp/src/middleware/admin_auth.rs`.
    let key_config = state
        .config
        .virtual_keys
        .iter()
        .find(|k| bool::from(k.key.as_bytes().ct_eq(token.as_bytes())))
        .ok_or_else(|| ProxyError::Unauthorized("Invalid API key".to_string()))?;

    if let Some(rl) = &key_config.rate_limit
        && let Err(retry_after) = state
            .rate_limit_backend
            .check_and_record(&key_config.name, rl)
            .await
    {
        RATE_LIMITED_TOTAL
            .with_label_values(&[&key_config.name])
            .inc();
        tracing::warn!(key_name = %key_config.name, "Rate limit exceeded");
        return Err(ProxyError::RateLimited {
            message: format!("Rate limit exceeded for key '{}'", key_config.name),
            retry_after,
        });
    }

    Ok(AuthOutcome {
        key_name: key_config.name.clone(),
        metrics_name: key_config.name.clone(),
        allowed_models: key_config.allowed_models.clone(),
        client_id: None, // Static keys have no control-plane identity
        budget_key: None,
        token_budget: None,
        budget_period: None,
        budget_anchor: None,
    })
}

// ── JWT path ──────────────────────────────────────────────────────────────────

fn looks_like_jwt(token: &str) -> bool {
    token.chars().filter(|&c| c == '.').count() == 2
}

/// Peek at the `iss` claim without verifying the signature.
/// Safe because we only use `iss` to look up the trusted issuer config;
/// full signature validation happens immediately after.
fn peek_iss(token: &str) -> Option<String> {
    let payload_b64 = token.split('.').nth(1)?;
    let payload_bytes = URL_SAFE_NO_PAD.decode(payload_b64).ok()?;
    let claims: PeekClaims = serde_json::from_slice(&payload_bytes).ok()?;
    Some(claims.iss)
}

async fn validate_jwt(token: &str, state: &AppState) -> Result<AuthOutcome, ProxyError> {
    // 1. Decode header (unauthenticated — only used for kid lookup)
    let header = jsonwebtoken::decode_header(token)
        .map_err(|_| ProxyError::Unauthorized("Invalid token".to_string()))?;

    // 2. Peek at iss to find the trusted issuer config
    let iss =
        peek_iss(token).ok_or_else(|| ProxyError::Unauthorized("Invalid token".to_string()))?;

    let issuer_cfg = state
        .config
        .trusted_issuers
        .iter()
        .find(|i| i.issuer == iss)
        .ok_or_else(|| ProxyError::Unauthorized("Invalid token".to_string()))?;

    // 3. Get decoding key from JWKS cache (refreshes if needed)
    let (decoding_key, alg) = state
        .jwks_cache
        .decoding_key(
            &issuer_cfg.jwks_uri,
            issuer_cfg.allowed_algorithms(),
            &header,
        )
        .await
        .ok_or_else(|| ProxyError::Unauthorized("Invalid token".to_string()))?;

    // 4. Full JWT validation (signature + expiry + issuer + optional audience)
    let mut validation = jsonwebtoken::Validation::new(alg);
    validation.set_issuer(&[&iss]);
    validation.validate_nbf = true;
    match &issuer_cfg.audience {
        Some(aud) => {
            validation.set_audience(&[aud]);
            // `set_audience` alone lets a token without an `aud` claim pass.
            validation.required_spec_claims.insert("aud".to_string());
        }
        None => {
            validation.validate_aud = false;
        }
    }

    let token_data: jsonwebtoken::TokenData<FerroxJwtClaims> =
        jsonwebtoken::decode(token, &decoding_key, &validation)
            .map_err(|_| ProxyError::Unauthorized("Invalid token".to_string()))?;

    // 5. Work out what the token may do
    let claims = token_data.claims;
    warn_about_flat_claims(&claims, &iss);
    let subject = claims.sub;
    let ferrox = claims.ferrox.unwrap_or_default();
    match (issuer_cfg.trust_claims, &issuer_cfg.policy) {
        (Some(false), Some(policy)) => {
            authorize_with_policy(&iss, policy, subject, ferrox, state).await
        }
        // The config check doesn't allow this. Without limits, allow nothing.
        (Some(false), None) => Err(ProxyError::Unauthorized("Invalid token".to_string())),
        _ => authorize_with_claims(subject, ferrox, state).await,
    }
}

/// For an issuer whose claims are trusted: the token says what it may do, and
/// what it doesn't limit is unlimited.
async fn authorize_with_claims(
    subject: String,
    claims: FerroxCustomClaims,
    state: &AppState,
) -> Result<AuthOutcome, ProxyError> {
    let key_name = claims.tenant_id.unwrap_or(subject);
    if let Some(limit) = claims.rate_limit {
        check_jwt_rate_limit(&key_name, &limit.into(), &key_name, &key_name, state).await?;
    }
    let client_id = claims
        .client_id
        .as_deref()
        .and_then(|id| Uuid::parse_str(id).ok());

    Ok(AuthOutcome {
        metrics_name: key_name.clone(),
        key_name,
        allowed_models: claims
            .allowed_models
            .unwrap_or_else(|| vec!["*".to_string()]),
        client_id,
        budget_key: client_id.map(|id| id.to_string()),
        token_budget: claims.token_budget,
        budget_period: claims.budget_period,
        budget_anchor: claims.budget_anchor,
    })
}

/// For any other issuer: its policy sets the limits, and the token can only
/// lower them. The claims `client_id`, `budget_period` and `budget_anchor` are
/// ignored, since they would let the issuer charge someone else's budget or
/// restart its own.
async fn authorize_with_policy(
    issuer: &str,
    policy: &IssuerPolicyConfig,
    subject: String,
    claims: FerroxCustomClaims,
    state: &AppState,
) -> Result<AuthOutcome, ProxyError> {
    let subject = claims.tenant_id.unwrap_or(subject);
    let key = subject_key(issuer, &subject);
    let key_name = format!("{issuer}|{subject}");
    let limit = policy.rate_limit(claims.rate_limit.map(Into::into));
    check_jwt_rate_limit(&key, &limit, &key_name, issuer, state).await?;

    let (token_budget, budget_period) = policy.token_budget(claims.token_budget).unzip();
    Ok(AuthOutcome {
        key_name,
        // The issuer can have any number of subjects.
        metrics_name: issuer.to_string(),
        allowed_models: policy.allowed_models(claims.allowed_models),
        client_id: None,
        budget_key: Some(key),
        token_budget,
        budget_period: budget_period.map(|period| period.as_str().to_string()),
        // Counted from the start of 1970, periods are calendar days and months.
        budget_anchor: Some(0),
    })
}

async fn check_jwt_rate_limit(
    key: &str,
    limit: &RateLimitConfig,
    key_name: &str,
    metrics_name: &str,
    state: &AppState,
) -> Result<(), ProxyError> {
    let result = state.rate_limit_backend.check_and_record(key, limit).await;
    result.map_err(|retry_after| {
        RATE_LIMITED_TOTAL.with_label_values(&[metrics_name]).inc();
        tracing::warn!(key_name = %key_name, "JWT rate limit exceeded");
        ProxyError::RateLimited {
            message: format!("Rate limit exceeded for '{key_name}'"),
            retry_after,
        }
    })
}

/// The docs once showed flat claims, such as `ferrox/rate_limit`, which are not
/// read. A token built that way has no limits, so tell the operator, once for
/// each issuer.
fn warn_about_flat_claims(claims: &FerroxJwtClaims, issuer: &str) {
    static WARNED: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

    if !claims.other.keys().any(|name| name.starts_with("ferrox/")) {
        return;
    }
    let mut warned = WARNED.lock().unwrap_or_else(PoisonError::into_inner);
    if warned.insert(issuer.to_string()) {
        tracing::warn!(
            issuer,
            "JWT claims that start with `ferrox/` are ignored, and so are the limits in them. \
             Put them in one `ferrox` object. This is logged once per issuer"
        );
    }
}

// ── Token extraction ──────────────────────────────────────────────────────────

fn extract_bearer_token(req: &Request) -> Result<String, ProxyError> {
    // Accept `x-api-key` first (Anthropic SDK style).
    if let Some(header) = req.headers().get("x-api-key") {
        let token = header
            .to_str()
            .map_err(|_| ProxyError::Unauthorized("Invalid x-api-key encoding".to_string()))?;
        if !token.is_empty() {
            return Ok(token.to_string());
        }
    }

    // Fall back to `Authorization: Bearer <token>` (OpenAI SDK style).
    let header = req
        .headers()
        .get("Authorization")
        .ok_or_else(|| ProxyError::Unauthorized("Missing Authorization header".to_string()))?;

    let value = header.to_str().map_err(|_| {
        ProxyError::Unauthorized("Invalid Authorization header encoding".to_string())
    })?;

    let token = value.strip_prefix("Bearer ").ok_or_else(|| {
        ProxyError::Unauthorized("Authorization header must use Bearer scheme".to_string())
    })?;

    if token.is_empty() {
        return Err(ProxyError::Unauthorized("Empty bearer token".to_string()));
    }

    Ok(token.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;

    fn build_request(auth_header: Option<&str>) -> HttpRequest<Body> {
        let mut builder = HttpRequest::builder().uri("/");
        if let Some(value) = auth_header {
            builder = builder.header("Authorization", value);
        }
        builder.body(Body::empty()).unwrap()
    }

    fn build_request_with_api_key(api_key: Option<&str>) -> HttpRequest<Body> {
        let mut builder = HttpRequest::builder().uri("/");
        if let Some(value) = api_key {
            builder = builder.header("x-api-key", value);
        }
        builder.body(Body::empty()).unwrap()
    }

    // ── x-api-key header ──────────────────────────────────────────────────────

    #[test]
    fn x_api_key_header_is_accepted() {
        let req = build_request_with_api_key(Some("sk-ant-my-key"));
        let token = extract_bearer_token(&req).unwrap();
        assert_eq!(token, "sk-ant-my-key");
    }

    #[test]
    fn x_api_key_takes_precedence_over_authorization() {
        let req = HttpRequest::builder()
            .uri("/")
            .header("x-api-key", "key-from-x-api-key")
            .header("Authorization", "Bearer key-from-bearer")
            .body(Body::empty())
            .unwrap();
        let token = extract_bearer_token(&req).unwrap();
        assert_eq!(token, "key-from-x-api-key");
    }

    #[test]
    fn empty_x_api_key_falls_through_to_authorization() {
        let req = HttpRequest::builder()
            .uri("/")
            .header("x-api-key", "")
            .header("Authorization", "Bearer fallback-key")
            .body(Body::empty())
            .unwrap();
        let token = extract_bearer_token(&req).unwrap();
        assert_eq!(token, "fallback-key");
    }

    #[test]
    fn missing_both_headers_returns_unauthorized() {
        let req = build_request_with_api_key(None);
        let err = extract_bearer_token(&req).unwrap_err();
        assert!(matches!(err, ProxyError::Unauthorized(_)));
    }

    // ── Authorization: Bearer header ──────────────────────────────────────────

    #[test]
    fn missing_auth_header_returns_unauthorized() {
        let req = build_request(None);
        let err = extract_bearer_token(&req).unwrap_err();
        assert!(matches!(err, ProxyError::Unauthorized(_)));
        assert!(err.to_string().contains("Missing Authorization header"));
    }

    #[test]
    fn non_bearer_scheme_returns_unauthorized() {
        let req = build_request(Some("Basic dXNlcjpwYXNz"));
        let err = extract_bearer_token(&req).unwrap_err();
        assert!(matches!(err, ProxyError::Unauthorized(_)));
        assert!(err.to_string().contains("Bearer scheme"));
    }

    #[test]
    fn empty_token_returns_unauthorized() {
        let req = build_request(Some("Bearer "));
        let err = extract_bearer_token(&req).unwrap_err();
        assert!(matches!(err, ProxyError::Unauthorized(_)));
        assert!(err.to_string().contains("Empty bearer token"));
    }

    #[test]
    fn valid_bearer_token_is_extracted() {
        let req = build_request(Some("Bearer sk-my-secret-key"));
        let token = extract_bearer_token(&req).unwrap();
        assert_eq!(token, "sk-my-secret-key");
    }

    /// Unknown claims are ignored, so a wrong name in the docs would give users
    /// tokens without limits and no error.
    #[test]
    fn the_documented_claims_are_the_ones_read() {
        let docs = include_str!("../../docs/user/virtual-keys.md");
        let example = docs
            .split("```json\n")
            .skip(1)
            .filter_map(|block| block.split("```").next())
            .find(|json| json.contains("\"iss\""))
            .expect("the docs show a JWT payload");
        let claims: FerroxJwtClaims = serde_json::from_str(example).unwrap();
        assert_eq!(claims.sub, "service-account-123");

        let ferrox = claims.ferrox.expect("a `ferrox` object");
        assert_eq!(ferrox.tenant_id.as_deref(), Some("team-backend"));
        let client_id = ferrox.client_id.expect("client_id");
        assert!(Uuid::parse_str(&client_id).is_ok(), "{client_id}");
        let models = ferrox.allowed_models.expect("allowed_models");
        assert_eq!(models, ["claude-sonnet", "gpt-4o"]);
        let rate_limit = ferrox.rate_limit.expect("rate_limit");
        assert_eq!(rate_limit.requests_per_minute, 120);
        assert_eq!(rate_limit.burst, 20);
        assert_eq!(ferrox.token_budget, Some(500_000));
        assert_eq!(ferrox.budget_period.as_deref(), Some("monthly"));
        assert_eq!(ferrox.budget_anchor, Some(1_735_689_600));
    }

    #[test]
    #[tracing_test::traced_test]
    fn flat_claims_give_one_warning_per_issuer() {
        let flat = r#"{"sub": "a", "exp": 1, "ferrox/tenant_id": "secret-value"}"#;
        let nested = r#"{"sub": "a", "exp": 1, "ferrox": {"tenant_id": "a"}, "ferrox-x": 1}"#;
        for (issuer, claims) in [
            ("https://flat.test", flat),
            ("https://flat.test", flat),
            ("https://also-flat.test", flat),
            ("https://nested.test", nested),
        ] {
            warn_about_flat_claims(&serde_json::from_str(claims).unwrap(), issuer);
        }
        logs_assert(|lines| {
            let warnings: Vec<_> = lines.iter().filter(|l| l.contains("WARN")).collect();
            let ok = warnings.len() == 2
                && warnings[0].contains("https://flat.test")
                && warnings[1].contains("https://also-flat.test");
            ok.then_some(()).ok_or_else(|| format!("{warnings:?}"))
        });
        assert!(!logs_contain("secret-value"));
    }

    #[test]
    fn looks_like_jwt_with_three_parts() {
        assert!(looks_like_jwt("aaa.bbb.ccc"));
    }

    #[test]
    fn looks_like_jwt_false_for_static_key() {
        assert!(!looks_like_jwt("sk-local-dev"));
        assert!(!looks_like_jwt("sk-ant-abc123"));
    }

    #[test]
    fn peek_iss_extracts_issuer() {
        // Build a minimal JWT payload: {"iss":"https://example.com","sub":"test"}
        use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
        let payload = r#"{"iss":"https://example.com","sub":"test","exp":9999999999}"#;
        let encoded = URL_SAFE_NO_PAD.encode(payload.as_bytes());
        let fake_jwt = format!("header.{}.sig", encoded);
        assert_eq!(peek_iss(&fake_jwt), Some("https://example.com".to_string()));
    }

    #[test]
    fn peek_iss_returns_none_for_invalid_base64() {
        assert_eq!(peek_iss("header.!!!.sig"), None);
    }

    #[test]
    fn peek_iss_returns_none_for_non_jwt() {
        assert_eq!(peek_iss("sk-local-dev"), None);
    }

    #[test]
    fn peek_iss_returns_none_when_iss_missing_from_payload() {
        let payload = r#"{"sub":"only-sub","exp":9999999999}"#;
        let encoded = URL_SAFE_NO_PAD.encode(payload.as_bytes());
        let fake_jwt = format!("header.{}.sig", encoded);
        assert_eq!(peek_iss(&fake_jwt), None);
    }

    #[test]
    fn looks_like_jwt_with_exactly_two_dots() {
        assert!(looks_like_jwt("a.b.c"));
    }

    #[test]
    fn looks_like_jwt_false_with_one_dot() {
        assert!(!looks_like_jwt("a.b"));
    }

    #[test]
    fn looks_like_jwt_false_with_three_dots() {
        assert!(!looks_like_jwt("a.b.c.d"));
    }

    #[test]
    fn looks_like_jwt_false_for_empty_string() {
        assert!(!looks_like_jwt(""));
    }

    // ── validate_static_key ───────────────────────────────────────────────────

    mod static_key_tests {
        use super::*;
        use std::collections::HashMap;
        use std::sync::{Arc, atomic::AtomicBool};

        use crate::config::{
            Config, DefaultsConfig, RateLimitConfig, RateLimitingConfig, ServerConfig,
            TelemetryConfig, VirtualKeyConfig,
        };
        use crate::metrics::Metrics;
        use crate::providers::ProviderRegistry;
        use crate::ratelimit::MemoryBackend;
        use crate::router::ModelRouter;
        use ferrox_jwks::JwksCache;

        fn config_with_key(key_str: &str, rpm: Option<u32>) -> Config {
            Config {
                server: ServerConfig::default(),
                telemetry: TelemetryConfig::default(),
                defaults: DefaultsConfig::default(),
                providers: vec![],
                classifiers: vec![],
                models: vec![],
                virtual_keys: vec![VirtualKeyConfig {
                    key: key_str.to_string(),
                    name: "test-key".to_string(),
                    description: None,
                    allowed_models: vec!["claude-sonnet".to_string()],
                    rate_limit: rpm.map(|r| RateLimitConfig {
                        requests_per_minute: r,
                        burst: 1,
                    }),
                }],
                trusted_issuers: vec![],
                jwks_cache_ttl_secs: 300,
                rate_limiting: RateLimitingConfig::default(),
                usage_database_url: None,
                event_endpoints: vec![],
            }
        }

        fn build_state(config: Config) -> AppState {
            let registry: ProviderRegistry = HashMap::new();
            let router = ModelRouter::from_config(&config, &registry).unwrap();
            let resolver = crate::classifier::RouteResolver::build(&config, router).unwrap();
            let jwks_cache = JwksCache::new(std::time::Duration::from_secs(300)).unwrap();
            AppState {
                rate_limit_backend: Arc::new(MemoryBackend::new()),
                resolver: Arc::new(resolver),
                providers: Arc::new(registry),
                metrics: Arc::new(Metrics::new()),
                ready: Arc::new(AtomicBool::new(true)),
                jwks_cache: Arc::new(jwks_cache),
                config: Arc::new(config),
                usage_writer: crate::usage_writer::noop_writer(),
                budget_enforcer: Arc::new(crate::budget_enforcer::NoopBudgetEnforcer),
                event_dispatcher: crate::event_dispatcher::noop_dispatcher(),
            }
        }

        #[tokio::test]
        async fn unknown_static_key_returns_unauthorized() {
            let state = build_state(config_with_key("sk-real", None));
            let err = validate_static_key("sk-wrong", &state).await.unwrap_err();
            assert!(matches!(err, ProxyError::Unauthorized(_)));
        }

        #[tokio::test]
        async fn valid_static_key_returns_correct_outcome() {
            let state = build_state(config_with_key("sk-real", None));
            let outcome = validate_static_key("sk-real", &state).await.unwrap();
            assert_eq!(outcome.key_name, "test-key");
            assert_eq!(outcome.allowed_models, vec!["claude-sonnet"]);
        }

        // ── Constant-time comparison (#144) ──────────────────────────────────
        //
        // Timing itself is not unit-testable; these pin the *behaviour* the
        // constant-time comparison must preserve. The equal-length and shared-
        // prefix cases are the ones a careless "fix" gets wrong.

        #[tokio::test]
        async fn wrong_key_of_equal_length_is_rejected() {
            let state = build_state(config_with_key("sk-abcdefgh", None));
            let err = validate_static_key("sk-abcdefgi", &state)
                .await
                .unwrap_err();
            assert!(matches!(err, ProxyError::Unauthorized(_)));
        }

        #[tokio::test]
        async fn wrong_key_of_different_length_is_rejected() {
            let state = build_state(config_with_key("sk-abcdefgh", None));
            for candidate in ["sk-abcdefg", "sk-abcdefghi", ""] {
                let err = validate_static_key(candidate, &state).await.unwrap_err();
                assert!(
                    matches!(err, ProxyError::Unauthorized(_)),
                    "candidate {candidate:?} should not authenticate"
                );
            }
        }

        #[tokio::test]
        async fn key_sharing_a_long_prefix_is_rejected() {
            // The exact shape a byte-at-a-time timing attack walks through:
            // every byte correct except the last.
            let state = build_state(config_with_key("sk-super-secret-value", None));
            let err = validate_static_key("sk-super-secret-valuX", &state)
                .await
                .unwrap_err();
            assert!(matches!(err, ProxyError::Unauthorized(_)));
        }

        #[tokio::test]
        async fn correct_key_still_authenticates_among_several() {
            // Guards the `.find()` rewrite: the predicate must still match the
            // right entry when more than one key is configured.
            let mut config = config_with_key("sk-first", None);
            config.virtual_keys.push(VirtualKeyConfig {
                key: "sk-second".to_string(),
                name: "second-key".to_string(),
                description: None,
                allowed_models: vec![],
                rate_limit: None,
            });
            let state = build_state(config);

            let outcome = validate_static_key("sk-second", &state).await.unwrap();
            assert_eq!(outcome.key_name, "second-key");
        }

        #[tokio::test]
        async fn rate_limited_static_key_returns_rate_limited_error() {
            // burst = 1, so the second request is denied
            let state = build_state(config_with_key("sk-real", Some(60)));
            let _ = validate_static_key("sk-real", &state).await.unwrap(); // first: ok
            let err = validate_static_key("sk-real", &state).await.unwrap_err();
            // 60 requests per minute: the next token is at most a second away.
            assert!(matches!(err, ProxyError::RateLimited { .. }));
            assert_eq!(ferrox_providers::error::retry_after_secs(&err), Some(1));
        }
    }

    // ── validate_jwt ──────────────────────────────────────────────────────────

    mod jwt_tests {
        use super::*;
        use std::collections::HashMap;
        use std::sync::{Arc, atomic::AtomicBool};

        use crate::config::{
            Config, DefaultsConfig, RateLimitingConfig, ServerConfig, TelemetryConfig,
            TrustedIssuerConfig,
        };
        use crate::metrics::Metrics;
        use crate::providers::ProviderRegistry;
        use crate::ratelimit::MemoryBackend;
        use crate::router::ModelRouter;
        use ferrox_jwks::JwksCache;

        const SECRET: &[u8] = b"test-secret-for-jwt-auth-tests";
        const KID: &str = "test-kid";
        const ISSUER: &str = "https://test.example.com";

        fn oct_jwks(kid: &str, secret: &[u8]) -> jsonwebtoken::jwk::JwkSet {
            let k = URL_SAFE_NO_PAD.encode(secret);
            serde_json::from_str(&format!(
                r#"{{"keys":[{{"kty":"oct","kid":"{}","alg":"HS256","k":"{}"}}]}}"#,
                kid, k
            ))
            .unwrap()
        }

        fn make_jwt(claims: serde_json::Value, secret: &[u8], kid: &str) -> String {
            let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
            header.kid = Some(kid.to_string());
            jsonwebtoken::encode(
                &header,
                &claims,
                &jsonwebtoken::EncodingKey::from_secret(secret),
            )
            .unwrap()
        }

        fn valid_claims() -> serde_json::Value {
            serde_json::json!({
                "sub": "test-service",
                "iss": ISSUER,
                "exp": 9_999_999_999u64,
            })
        }

        fn config_with_issuer(issuer: &str, audience: Option<&str>) -> Config {
            Config {
                server: ServerConfig::default(),
                telemetry: TelemetryConfig::default(),
                defaults: DefaultsConfig::default(),
                providers: vec![],
                classifiers: vec![],
                models: vec![],
                virtual_keys: vec![],
                trusted_issuers: vec![TrustedIssuerConfig {
                    issuer: issuer.to_string(),
                    jwks_uri: format!("{}/jwks.json", issuer),
                    audience: audience.map(str::to_string),
                    algorithms: None,
                    trust_claims: None,
                    policy: None,
                }],
                jwks_cache_ttl_secs: 300,
                rate_limiting: RateLimitingConfig::default(),
                usage_database_url: None,
                event_endpoints: vec![],
            }
        }

        async fn build_state(config: Config) -> AppState {
            let registry: ProviderRegistry = HashMap::new();
            let router = ModelRouter::from_config(&config, &registry).unwrap();
            let resolver = crate::classifier::RouteResolver::build(&config, router).unwrap();
            let jwks_cache =
                JwksCache::new(std::time::Duration::from_secs(config.jwks_cache_ttl_secs)).unwrap();
            jwks_cache.seed(&format!("{}/jwks.json", ISSUER), oct_jwks(KID, SECRET));
            AppState {
                rate_limit_backend: Arc::new(MemoryBackend::new()),
                resolver: Arc::new(resolver),
                providers: Arc::new(registry),
                metrics: Arc::new(Metrics::new()),
                ready: Arc::new(AtomicBool::new(true)),
                jwks_cache: Arc::new(jwks_cache),
                config: Arc::new(config),
                usage_writer: crate::usage_writer::noop_writer(),
                budget_enforcer: Arc::new(crate::budget_enforcer::NoopBudgetEnforcer),
                event_dispatcher: crate::event_dispatcher::noop_dispatcher(),
            }
        }

        #[tokio::test]
        async fn untrusted_issuer_returns_unauthorized() {
            let state = build_state(config_with_issuer(ISSUER, None)).await;
            let token = make_jwt(
                serde_json::json!({"sub":"s","iss":"https://evil.com","exp":9_999_999_999u64}),
                SECRET,
                KID,
            );
            let err = validate_jwt(&token, &state).await.unwrap_err();
            assert!(matches!(err, ProxyError::Unauthorized(_)));
        }

        #[tokio::test]
        async fn algorithm_that_is_not_allowed_returns_unauthorized() {
            let mut config = config_with_issuer(ISSUER, None);
            config.trusted_issuers[0].algorithms = Some(vec![jsonwebtoken::Algorithm::RS256]);
            let state = build_state(config).await;
            let token = make_jwt(valid_claims(), SECRET, KID);
            let err = validate_jwt(&token, &state).await.unwrap_err();
            assert!(matches!(err, ProxyError::Unauthorized(_)));
        }

        #[tokio::test]
        async fn untrusted_claims_without_a_policy_return_unauthorized() {
            let mut config = config_with_issuer(ISSUER, None);
            config.trusted_issuers[0].trust_claims = Some(false);
            // So that the shared secret is not the reason.
            config.trusted_issuers[0].algorithms = Some(vec![jsonwebtoken::Algorithm::HS256]);
            let state = build_state(config).await;
            let token = make_jwt(valid_claims(), SECRET, KID);
            let err = validate_jwt(&token, &state).await.unwrap_err();
            assert!(matches!(err, ProxyError::Unauthorized(_)));
        }

        #[tokio::test]
        async fn expired_jwt_returns_unauthorized() {
            let state = build_state(config_with_issuer(ISSUER, None)).await;
            let token = make_jwt(
                serde_json::json!({"sub":"s","iss":ISSUER,"exp":1u64}), // exp in the past
                SECRET,
                KID,
            );
            let err = validate_jwt(&token, &state).await.unwrap_err();
            assert!(matches!(err, ProxyError::Unauthorized(_)));
        }

        #[tokio::test]
        async fn tampered_signature_returns_unauthorized() {
            let state = build_state(config_with_issuer(ISSUER, None)).await;
            let token = make_jwt(valid_claims(), SECRET, KID);
            // Append garbage to break the signature
            let tampered = format!("{}xyz", token);
            let err = validate_jwt(&tampered, &state).await.unwrap_err();
            assert!(matches!(err, ProxyError::Unauthorized(_)));
        }

        #[tokio::test]
        async fn wrong_secret_returns_unauthorized() {
            let state = build_state(config_with_issuer(ISSUER, None)).await;
            // Signed with a different secret than what the JWKS cache has
            let token = make_jwt(valid_claims(), b"completely-different-secret", KID);
            let err = validate_jwt(&token, &state).await.unwrap_err();
            assert!(matches!(err, ProxyError::Unauthorized(_)));
        }

        #[tokio::test]
        async fn valid_jwt_without_ferrox_claims_falls_back_to_sub() {
            let state = build_state(config_with_issuer(ISSUER, None)).await;
            let token = make_jwt(valid_claims(), SECRET, KID);
            let outcome = validate_jwt(&token, &state).await.unwrap();
            assert_eq!(outcome.key_name, "test-service"); // from sub
            assert_eq!(outcome.allowed_models, vec!["*"]); // default
        }

        #[tokio::test]
        async fn valid_jwt_with_ferrox_tenant_id_uses_tenant_id() {
            let state = build_state(config_with_issuer(ISSUER, None)).await;
            let token = make_jwt(
                serde_json::json!({
                    "sub": "test-service",
                    "iss": ISSUER,
                    "exp": 9_999_999_999u64,
                    "ferrox": { "tenant_id": "payments-team" }
                }),
                SECRET,
                KID,
            );
            let outcome = validate_jwt(&token, &state).await.unwrap();
            assert_eq!(outcome.key_name, "payments-team");
        }

        #[tokio::test]
        async fn valid_jwt_with_allowed_models_restricts_access() {
            let state = build_state(config_with_issuer(ISSUER, None)).await;
            let token = make_jwt(
                serde_json::json!({
                    "sub": "s",
                    "iss": ISSUER,
                    "exp": 9_999_999_999u64,
                    "ferrox": { "allowed_models": ["claude-sonnet", "gpt-4o"] }
                }),
                SECRET,
                KID,
            );
            let outcome = validate_jwt(&token, &state).await.unwrap();
            assert_eq!(outcome.allowed_models, vec!["claude-sonnet", "gpt-4o"]);
        }

        #[tokio::test]
        async fn valid_jwt_with_rate_limit_enforces_burst() {
            let state = build_state(config_with_issuer(ISSUER, None)).await;
            let make_token = || {
                make_jwt(
                    serde_json::json!({
                        "sub": "s",
                        "iss": ISSUER,
                        "exp": 9_999_999_999u64,
                        "ferrox": { "rate_limit": { "requests_per_minute": 60, "burst": 1 } }
                    }),
                    SECRET,
                    KID,
                )
            };
            // First request: allowed
            assert!(validate_jwt(&make_token(), &state).await.is_ok());
            // Second request: bucket exhausted (burst = 1)
            let err = validate_jwt(&make_token(), &state).await.unwrap_err();
            // 60 requests per minute: the next token is at most a second away.
            assert!(matches!(err, ProxyError::RateLimited { .. }));
            assert_eq!(ferrox_providers::error::retry_after_secs(&err), Some(1));
        }

        #[tokio::test]
        async fn jwt_with_correct_audience_passes_validation() {
            let state = build_state(config_with_issuer(ISSUER, Some("ferrox"))).await;
            let token = make_jwt(
                serde_json::json!({
                    "sub": "s",
                    "iss": ISSUER,
                    "aud": "ferrox",
                    "exp": 9_999_999_999u64
                }),
                SECRET,
                KID,
            );
            assert!(validate_jwt(&token, &state).await.is_ok());
        }

        #[tokio::test]
        async fn jwt_audience_can_be_a_list() {
            let state = build_state(config_with_issuer(ISSUER, Some("ferrox"))).await;
            let mut claims = valid_claims();

            claims["aud"] = serde_json::json!(["another-service", "ferrox"]);
            let token = make_jwt(claims.clone(), SECRET, KID);
            assert!(validate_jwt(&token, &state).await.is_ok());

            for aud in [
                serde_json::json!(["another-service"]),
                serde_json::json!([]),
            ] {
                claims["aud"] = aud;
                let token = make_jwt(claims.clone(), SECRET, KID);
                let err = validate_jwt(&token, &state).await.unwrap_err();
                assert!(matches!(err, ProxyError::Unauthorized(_)));
            }
        }

        #[tokio::test]
        async fn jwt_without_audience_is_rejected_when_one_is_configured() {
            let state = build_state(config_with_issuer(ISSUER, Some("ferrox"))).await;
            let token = make_jwt(valid_claims(), SECRET, KID);
            let err = validate_jwt(&token, &state).await.unwrap_err();
            assert!(matches!(err, ProxyError::Unauthorized(_)));
        }

        #[tokio::test]
        async fn jwt_audience_is_not_checked_when_none_is_configured() {
            let state = build_state(config_with_issuer(ISSUER, None)).await;
            let mut claims = valid_claims();
            claims["aud"] = serde_json::json!("another-service");
            let token = make_jwt(claims, SECRET, KID);
            assert!(validate_jwt(&token, &state).await.is_ok());
        }

        #[tokio::test]
        async fn jwt_with_wrong_audience_returns_unauthorized() {
            let state = build_state(config_with_issuer(ISSUER, Some("ferrox"))).await;
            let token = make_jwt(
                serde_json::json!({
                    "sub": "s",
                    "iss": ISSUER,
                    "aud": "some-other-service",
                    "exp": 9_999_999_999u64
                }),
                SECRET,
                KID,
            );
            let err = validate_jwt(&token, &state).await.unwrap_err();
            assert!(matches!(err, ProxyError::Unauthorized(_)));
        }
    }
}
