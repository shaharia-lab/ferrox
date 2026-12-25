//! A Bedrock primary that is throttled, unavailable or denied fails over to
//! its fallback like any other provider, after `defaults.retry` (and only it)
//! retried the transient errors; a client error is returned as-is. Real
//! Bedrock and OpenAI adapters, each against a mock upstream, driven through
//! `dispatch` on the configured pool.

use wiremock::matchers::{method, path, path_regex};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::config::Config;
use crate::error::ProxyError;
use crate::handlers::chat::dispatch_non_stream;
use crate::types::ChatCompletionRequest;

const MAX_ATTEMPTS: u64 = 2;

/// The fallback's answer.
fn completion() -> serde_json::Value {
    serde_json::json!({
        "id": "chatcmpl-fallback", "object": "chat.completion", "created": 0, "model": "m",
        "choices": [{"index": 0, "message": {"role": "assistant", "content": "from fallback"},
                     "finish_reason": "stop"}],
        "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2}
    })
}

struct Case {
    bedrock: MockServer,
    fallback: MockServer,
    pool: std::sync::Arc<crate::lb::RoutePool>,
    config: Config,
}

/// A failover alias: Bedrock (answering `status`/`error_type` to every call)
/// as the primary, an OpenAI provider as the fallback. Every breaker opens on
/// its first failure and stays open.
async fn case(status: u16, error_type: &str) -> Case {
    let bedrock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path_regex("^/model/.+/converse$"))
        .respond_with(
            ResponseTemplate::new(status)
                .insert_header("x-amzn-errortype", error_type)
                .set_body_json(serde_json::json!({"message": format!("{error_type} from mock")})),
        )
        .mount(&bedrock)
        .await;
    let fallback = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(completion()))
        .mount(&fallback)
        .await;

    let config: Config = serde_json::from_value(serde_json::json!({
        "defaults": {
            "retry": {"max_attempts": MAX_ATTEMPTS, "initial_backoff_ms": 1,
                      "max_backoff_ms": 1, "jitter": false},
            "circuit_breaker": {"failure_threshold": 1, "success_threshold": 1,
                                "recovery_timeout_secs": 600}
        },
        "providers": [
            {"name": "bedrock-primary", "type": "bedrock", "aws": {
                "region": "us-east-1", "endpoint_url": bedrock.uri(),
                "auth": {"access_key_id": "AKIDTEST", "secret_access_key": "secret"}}},
            {"name": "openai-fallback", "type": "openai", "api_key": "k",
             "base_url": format!("{}/v1", fallback.uri())},
        ],
        "models": [{"alias": "bedrock-failover", "routing": {
            "strategy": "failover",
            "targets": [{"provider": "bedrock-primary",
                         "model_id": "anthropic.claude-3-haiku-20240307-v1:0"}],
            "fallback": [{"provider": "openai-fallback", "model_id": "m"}]}}]
    }))
    .unwrap();
    let registry = crate::providers::build_registry(&config.providers, &config.defaults)
        .await
        .unwrap();
    let router = crate::router::ModelRouter::from_config(&config, &registry).unwrap();
    let pool = router.resolve("bedrock-failover").unwrap();
    Case {
        bedrock,
        fallback,
        pool,
        config,
    }
}

fn request() -> ChatCompletionRequest {
    serde_json::from_value(serde_json::json!({
        "model": "bedrock-failover",
        "messages": [{"role": "user", "content": "hi"}],
    }))
    .unwrap()
}

async fn calls(server: &MockServer) -> u64 {
    server.received_requests().await.unwrap().len() as u64
}

#[tokio::test]
async fn transient_bedrock_errors_are_retried_then_fail_over() {
    for (status, error_type) in [
        (429, "ThrottlingException"),
        (503, "ServiceUnavailableException"),
        (500, "InternalServerException"),
    ] {
        let c = case(status, error_type).await;
        let (resp, provider, _) =
            dispatch_non_stream(&c.pool, &request(), &c.config.defaults.retry)
                .await
                .unwrap_or_else(|e| panic!("{status} did not fail over: {e}"));
        assert_eq!(provider, "openai-fallback", "{status}");
        assert_eq!(resp.id, "chatcmpl-fallback");
        // `defaults.retry` retried it, and the SDK added no attempts of its own.
        assert_eq!(calls(&c.bedrock).await, MAX_ATTEMPTS, "{status}");
        assert_eq!(calls(&c.fallback).await, 1);
        assert!(
            !c.pool.targets[0].circuit_breaker.can_serve(),
            "{status} did not count against the breaker"
        );
    }
}

#[tokio::test]
async fn access_denied_fails_over_without_a_retry() {
    let c = case(403, "AccessDeniedException").await;
    let (_, provider, _) = dispatch_non_stream(&c.pool, &request(), &c.config.defaults.retry)
        .await
        .unwrap();
    assert_eq!(provider, "openai-fallback");
    assert_eq!(calls(&c.bedrock).await, 1);
    assert!(!c.pool.targets[0].circuit_breaker.can_serve());
}

#[tokio::test]
async fn client_errors_are_returned_to_the_client() {
    let c = case(400, "ValidationException").await;
    let e = dispatch_non_stream(&c.pool, &request(), &c.config.defaults.retry)
        .await
        .expect_err("a 400 is not failed over");
    match e {
        ProxyError::ProviderError {
            provider,
            status,
            message,
            ..
        } => {
            assert_eq!(provider, "bedrock-primary");
            assert_eq!(status, 400);
            assert!(
                message.contains("ValidationException from mock"),
                "{message}"
            );
        }
        other => panic!("expected ProviderError 400, got {other:?}"),
    }
    assert_eq!(calls(&c.bedrock).await, 1);
    assert_eq!(calls(&c.fallback).await, 0);
    assert!(c.pool.targets[0].circuit_breaker.can_serve());
}
