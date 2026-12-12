//! Neither token of Anthropic Workload Identity Federation may reach a log or
//! an error.
//!
//! In a test binary of its own, with a global subscriber: `tracing` caches for
//! the whole process whether a callsite is enabled, so a test running next to
//! this one could disable the very lines it looks for. Keep it the only test
//! here.
#![cfg(feature = "anthropic")]

use std::io::Write;
use std::sync::{Arc, Mutex};

use ferrox_providers::config::DefaultsConfig;
use ferrox_providers::error::ProxyError;
use ferrox_providers::providers::ProviderAdapter;
use ferrox_providers::providers::anthropic::AnthropicAdapter;
use serde_json::json;
use wiremock::matchers::path;
use wiremock::{Mock, MockServer, ResponseTemplate};

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Write for Logs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The error of a request that found no usable credential.
async fn unavailable(adapter: &AnthropicAdapter) -> String {
    let request = serde_json::from_value(json!({
        "model": "m", "messages": [{"role": "user", "content": "hi"}]
    }))
    .unwrap();
    match adapter.chat(&request, "claude-x").await {
        Err(e @ ProxyError::CredentialUnavailable { .. }) => format!("{e} {e:?}"),
        other => panic!("expected CredentialUnavailable, got {other:?}"),
    }
}

#[tokio::test]
async fn tokens_never_reach_logs_or_errors() {
    let logs = Logs::default();
    let writer = logs.clone();
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::TRACE)
        .with_writer(move || writer.clone())
        .init();

    let file = std::env::temp_dir().join(format!("ferrox-{}", uuid::Uuid::new_v4()));
    let server = MockServer::start().await;
    let config = serde_json::from_value(json!({
        "name": "claude", "type": "anthropic", "base_url": server.uri(),
        "federation": {"identity_token_file": file, "federation_rule_id": "fdrl_1",
                       "organization_id": "org-1"}
    }))
    .unwrap();
    let adapter = AnthropicAdapter::new(&config, &DefaultsConfig::default()).unwrap();

    // The token endpoint refuses, and echoes the token back.
    Mock::given(path("/v1/oauth/token"))
        .respond_with(
            ResponseTemplate::new(401)
                .insert_header("request-id", "req_refused")
                .set_body_string("denied identity-1"),
        )
        .mount(&server)
        .await;
    std::fs::write(&file, "identity-1").unwrap();
    let refused = unavailable(&adapter).await;

    // It issues a token, which the API then rejects.
    server.reset().await;
    Mock::given(path("/v1/oauth/token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!({"access_token": "access-for-2", "expires_in": 600})),
        )
        .mount(&server)
        .await;
    Mock::given(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(401).insert_header("request-id", "req_rejected"))
        .mount(&server)
        .await;
    std::fs::write(&file, "identity-2").unwrap();
    let rejected = unavailable(&adapter).await;
    std::fs::remove_file(&file).unwrap();

    let logged = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    // The mock server logs the requests it receives.
    let logged: Vec<&str> = logged.lines().filter(|l| !l.contains("wiremock")).collect();
    let logged = logged.join("\n");
    assert!(logged.contains("req_refused"), "the refusal is logged");
    assert!(logged.contains("req_rejected"), "the API's 401 is logged");
    for text in [&logged, &refused, &rejected] {
        assert!(!text.contains("identity-"), "{text}");
        assert!(!text.contains("access-for"), "{text}");
    }
}
