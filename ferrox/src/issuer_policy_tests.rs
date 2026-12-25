//! Requests with tokens of issuers that have a policy, through the whole
//! gateway.

use std::sync::{Arc, atomic::AtomicBool};
use std::time::Duration;

use aws_lc_rs::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use serde_json::{Value, json};
use tower::ServiceExt;
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::budget_enforcer::{DEFAULT_RESERVE_TOKENS, RecordingBudget};
use crate::config::Config;
use crate::event_dispatcher::EventDispatcher;
use crate::issuer_policy::subject_key;
use crate::state::AppState;

const PARTNER_A: &str = "https://a.example.com";
const PARTNER_B: &str = "https://b.example.com";
const TRUSTED: &str = "https://cp.example.com";
const SHARED_SECRET: &[u8] = b"a-secret-that-the-key-set-also-has";

struct Gateway {
    app: axum::Router,
    budget: Arc<RecordingBudget>,
    events: tokio::sync::mpsc::Receiver<crate::event_dispatcher::TokenUsageEvent>,
    key: jsonwebtoken::EncodingKey,
    _upstream: MockServer,
}

impl Gateway {
    /// The issuers all sign with the same key, so only their names tell them
    /// apart. The burst of the policies is 2, and at most 3 on request.
    async fn new() -> Self {
        let upstream = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "c", "object": "chat.completion", "created": 0, "model": "m",
                "choices": [{
                    "index": 0, "finish_reason": "stop",
                    "message": {"role": "assistant", "content": "ok"},
                }],
                "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15},
            })))
            .mount(&upstream)
            .await;

        let partner = |issuer: &str| {
            json!({
                "issuer": issuer,
                "jwks_uri": format!("{issuer}/jwks.json"),
                "audience": "ferrox",
                "trust_claims": false,
                "policy": {
                    "allowed_models": ["fast"],
                    "default_rate_limit": {"requests_per_minute": 1, "burst": 2},
                    "max_rate_limit": {"requests_per_minute": 1, "burst": 3},
                    "default_token_budget": 100_000,
                    "budget_period": "monthly",
                },
            })
        };
        let target = json!({
            "strategy": "failover", "targets": [{"provider": "mock", "model_id": "m"}],
        });
        let config: Config = serde_json::from_value(json!({
            "defaults": {"retry": {"max_attempts": 1, "jitter": false}},
            "providers": [{
                "name": "mock", "type": "openai", "api_key": "k",
                "base_url": format!("{}/v1", upstream.uri()),
            }],
            "models": [
                {"alias": "fast", "routing": target},
                {"alias": "smart", "routing": target},
            ],
            "trusted_issuers": [
                partner(PARTNER_A),
                partner(PARTNER_B),
                {
                    "issuer": TRUSTED,
                    "jwks_uri": format!("{TRUSTED}/jwks.json"),
                    "trust_claims": true,
                },
            ],
        }))
        .unwrap();

        let pair = EcdsaKeyPair::generate(&ECDSA_P256_SHA256_FIXED_SIGNING).unwrap();
        // An uncompressed point: 4, then x and y with 32 bytes each.
        let (x, y) = pair.public_key().as_ref()[1..].split_at(32);
        let keys: jsonwebtoken::jwk::JwkSet = serde_json::from_value(json!({"keys": [
            {
                "kty": "EC", "crv": "P-256", "kid": "ec", "alg": "ES256",
                "x": URL_SAFE_NO_PAD.encode(x), "y": URL_SAFE_NO_PAD.encode(y),
            },
            {
                "kty": "oct", "kid": "shared", "alg": "HS256",
                "k": URL_SAFE_NO_PAD.encode(SHARED_SECRET),
            },
        ]}))
        .unwrap();
        let jwks_cache = ferrox_jwks::JwksCache::new(Duration::from_secs(300)).unwrap();
        for issuer in [PARTNER_A, PARTNER_B, TRUSTED] {
            jwks_cache.seed(&format!("{issuer}/jwks.json"), keys.clone());
        }

        let registry = crate::providers::build_registry(&config.providers, &config.defaults)
            .await
            .unwrap();
        let router = crate::router::ModelRouter::from_config(&config, &registry).unwrap();
        let resolver = crate::classifier::RouteResolver::build(&config, router).unwrap();
        let budget = Arc::new(RecordingBudget::default());
        let (event_dispatcher, events) = EventDispatcher::channel(8);
        let state = AppState {
            rate_limit_backend: Arc::new(crate::ratelimit::MemoryBackend::new()),
            resolver: Arc::new(resolver),
            providers: Arc::new(registry),
            metrics: Arc::new(crate::metrics::Metrics::new()),
            ready: Arc::new(AtomicBool::new(true)),
            jwks_cache: Arc::new(jwks_cache),
            config: Arc::new(config),
            usage_writer: crate::usage_writer::noop_writer(),
            budget_enforcer: budget.clone(),
            event_dispatcher,
        };
        Self {
            app: crate::server::build_router(state),
            budget,
            events,
            key: jsonwebtoken::EncodingKey::from_ec_der(pair.to_pkcs8v1().unwrap().as_ref()),
            _upstream: upstream,
        }
    }

    fn sign(&self, claims: &Value) -> String {
        let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::ES256);
        header.kid = Some("ec".to_string());
        jsonwebtoken::encode(&header, claims, &self.key).unwrap()
    }

    async fn send(&self, token: &str, model: &str) -> StatusCode {
        let body = json!({"model": model, "messages": [{"role": "user", "content": "hi"}]});
        let request = Request::post("/v1/chat/completions")
            .header("authorization", format!("Bearer {token}"))
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        self.app.clone().oneshot(request).await.unwrap().status()
    }

    /// How many of 5 requests pass the rate limit.
    async fn allowed(&self, claims: &Value) -> usize {
        let token = self.sign(claims);
        let mut allowed = 0;
        for _ in 0..5 {
            match self.send(&token, "fast").await {
                StatusCode::OK => allowed += 1,
                status => assert_eq!(status, StatusCode::TOO_MANY_REQUESTS),
            }
        }
        allowed
    }
}

fn claims(issuer: &str, subject: &str, ferrox: Value) -> Value {
    json!({
        "iss": issuer, "sub": subject, "aud": "ferrox", "exp": 9_999_999_999u64,
        "ferrox": ferrox,
    })
}

#[tokio::test]
async fn a_token_cannot_use_more_models_than_the_policy_allows() {
    let gateway = Gateway::new().await;
    for (subject, models, fast, smart) in [
        ("none", Value::Null, StatusCode::OK, StatusCode::FORBIDDEN),
        ("all", json!(["*"]), StatusCode::OK, StatusCode::FORBIDDEN),
        (
            "other",
            json!(["smart"]),
            StatusCode::FORBIDDEN,
            StatusCode::FORBIDDEN,
        ),
    ] {
        let claims = claims(PARTNER_A, subject, json!({"allowed_models": models}));
        let token = gateway.sign(&claims);
        assert_eq!(gateway.send(&token, "fast").await, fast, "{subject}");
        assert_eq!(gateway.send(&token, "smart").await, smart, "{subject}");
    }
}

#[tokio::test]
async fn a_token_can_only_lower_the_rate_limit() {
    let gateway = Gateway::new().await;
    for (subject, burst, expected) in [("low", 1, 1), ("high", 100, 3), ("zero", 0, 0)] {
        let limit = json!({"rate_limit": {"requests_per_minute": 1, "burst": burst}});
        let claims = claims(PARTNER_A, subject, limit);
        assert_eq!(gateway.allowed(&claims).await, expected, "{subject}");
    }
    let without_claims = json!({
        "iss": PARTNER_A, "sub": "none", "aud": "ferrox", "exp": 9_999_999_999u64,
    });
    assert_eq!(gateway.allowed(&without_claims).await, 2);
}

#[tokio::test]
async fn issuers_do_not_share_a_rate_limit() {
    let gateway = Gateway::new().await;
    let limit = json!({"rate_limit": {"requests_per_minute": 1, "burst": 2}});
    for issuer in [PARTNER_A, PARTNER_B, TRUSTED] {
        let claims = claims(issuer, "app", limit.clone());
        assert_eq!(gateway.allowed(&claims).await, 2, "{issuer}");
        assert_eq!(gateway.allowed(&claims).await, 0, "{issuer}");
    }

    // A trusted issuer that uses the name of a partner's counter or log entry
    // doesn't get that counter either.
    let name = format!("{PARTNER_A}|app");
    let claims = claims(TRUSTED, &name, limit);
    assert_eq!(gateway.allowed(&claims).await, 2);
}

#[tokio::test]
async fn a_token_cannot_choose_whose_budget_it_uses() {
    let mut gateway = Gateway::new().await;
    let token = gateway.sign(&claims(
        PARTNER_A,
        "ignored",
        json!({
            "tenant_id": "app",
            "client_id": "550e8400-e29b-41d4-a716-446655440000",
            "budget_period": "daily",
            "budget_anchor": 1_735_689_600,
        }),
    ));
    assert_eq!(gateway.send(&token, "fast").await, StatusCode::OK);

    assert_eq!(
        gateway.budget.reconciles(),
        vec![(
            subject_key(PARTNER_A, "app"),
            "monthly".to_string(),
            DEFAULT_RESERVE_TOKENS,
            15
        )]
    );
    let event = gateway.events.recv().await.unwrap();
    assert_eq!(event.key_name, format!("{PARTNER_A}|app"));
}

#[tokio::test]
async fn metrics_name_the_issuer_and_not_the_subject() {
    let gateway = Gateway::new().await;
    let claims = claims(PARTNER_B, "metrics-subject", Value::Null);
    assert_eq!(gateway.allowed(&claims).await, 2);

    let metrics = prometheus::TextEncoder::new()
        .encode_to_string(&prometheus::gather())
        .unwrap();
    for name in ["ferrox_requests_total", "ferrox_rate_limited_total"] {
        let label = format!("key_name=\"{PARTNER_B}\"");
        assert!(
            metrics
                .lines()
                .any(|line| line.starts_with(name) && line.contains(&label)),
            "{name}"
        );
    }
    assert!(!metrics.contains("metrics-subject"));
}

#[tokio::test]
async fn a_shared_secret_works_only_for_a_trusted_issuer() {
    let gateway = Gateway::new().await;
    let mut header = jsonwebtoken::Header::new(jsonwebtoken::Algorithm::HS256);
    header.kid = Some("shared".to_string());
    let key = jsonwebtoken::EncodingKey::from_secret(SHARED_SECRET);
    for (issuer, expected) in [
        (PARTNER_A, StatusCode::UNAUTHORIZED),
        (TRUSTED, StatusCode::OK),
    ] {
        let claims = claims(issuer, "hs256", Value::Null);
        let token = jsonwebtoken::encode(&header, &claims, &key).unwrap();
        assert_eq!(gateway.send(&token, "fast").await, expected, "{issuer}");
    }
}

#[tokio::test]
async fn a_token_is_not_valid_before_its_nbf() {
    let gateway = Gateway::new().await;
    for issuer in [PARTNER_A, TRUSTED] {
        for (nbf, expected) in [
            (1u64, StatusCode::OK),
            (9_999_999_000, StatusCode::UNAUTHORIZED),
        ] {
            let mut claims = claims(issuer, "nbf", Value::Null);
            claims["nbf"] = json!(nbf);
            let token = gateway.sign(&claims);
            assert_eq!(gateway.send(&token, "fast").await, expected, "{issuer}");
        }
    }
}
