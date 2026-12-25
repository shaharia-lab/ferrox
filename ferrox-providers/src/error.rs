use std::time::Duration;

#[cfg(feature = "axum")]
use axum::{
    Json,
    http::{StatusCode, header::RETRY_AFTER},
    response::{IntoResponse, Response},
};
use serde_json::json;
use thiserror::Error;

#[derive(Debug, Error)]
#[allow(dead_code)] // RateLimited/CircuitOpen used in Phase 2
pub enum ProxyError {
    #[error("Unauthorized: {0}")]
    Unauthorized(String),

    #[error("Forbidden: {0}")]
    Forbidden(String),

    /// The client's request is malformed or asks for something the gateway
    /// does not support. Served as an OpenAI `invalid_request_error` 400;
    /// `param` names the offending field (e.g. `tools[2].type`).
    #[error("Invalid request: {message}")]
    InvalidRequest {
        message: String,
        param: Option<String>,
    },

    #[error("Model not found: {0}")]
    ModelNotFound(String),

    #[error("Rate limited: {message}")]
    RateLimited {
        message: String,
        /// How long until a request can succeed again, if known.
        retry_after: Option<Duration>,
    },

    #[error("Budget exceeded: {message}")]
    BudgetExceeded {
        message: String,
        /// How long until the budget resets, if known.
        retry_after: Option<Duration>,
    },

    #[error("Circuit open: {0}")]
    CircuitOpen(String),

    #[error("Provider error from {provider} (status {status}): {message}")]
    ProviderError {
        provider: String,
        status: u16,
        message: String,
        /// How long the provider asked to wait (its `Retry-After` header).
        retry_after: Option<Duration>,
    },

    /// An OpenAI-format upstream reported an error *inside* a stream it had
    /// already answered with 200: a `data:` frame holding
    /// `{"error":{…}}`. `body` is that frame exactly as received, so the
    /// OpenAI chat surface can forward it byte for byte; `message` is the
    /// upstream's `error.message`, and `status` its `error.code` when that is
    /// an HTTP error status (else 502).
    #[error("Provider stream error from {provider} (status {status}): {message}")]
    ProviderStreamError {
        provider: String,
        status: u16,
        message: String,
        body: String,
    },

    #[error("Upstream timeout: {0}")]
    UpstreamTimeout(String),

    #[error("Stream error: {0}")]
    StreamError(String),

    #[error("Config error: {0}")]
    ConfigError(String),

    #[error("Serialization error: {0}")]
    SerializationError(#[from] serde_json::Error),

    /// Build it with `From<reqwest::Error>`, which keeps the upstream URL out.
    #[error("HTTP client error: {0}")]
    HttpClientError(#[source] reqwest::Error),

    #[error("AWS error: {0}")]
    AwsError(String),

    /// The gateway has no usable credential for a provider: a short-lived token
    /// it obtains itself, or AWS credentials. Not the client's fault, so never
    /// a 401.
    #[error("No usable credential for provider {provider}: {message}")]
    CredentialUnavailable { provider: String, message: String },
}

/// A reqwest error prints the request URL, and the text of a `ProxyError` is
/// served to clients, so the operator's upstream address is removed here.
impl From<reqwest::Error> for ProxyError {
    fn from(e: reqwest::Error) -> Self {
        let e = e.without_url();
        if e.is_timeout() {
            Self::UpstreamTimeout("the provider did not respond in time".to_string())
        } else {
            Self::HttpClientError(e)
        }
    }
}

/// `StatusCode::from_u16` accepts 100..=999; anything else is not a valid HTTP
/// status and falls back to 502, matching what the axum layer did when it owned
/// this decision.
fn http_status_or_bad_gateway(status: u16) -> u16 {
    if (100..=999).contains(&status) {
        status
    } else {
        502
    }
}

/// Maps every variant onto an OpenAI-shaped JSON error body —
/// `{"error":{"message":…,"type":…,"code":…}}` — plus the HTTP status to serve
/// it with.
///
/// Framework-free on purpose: a consumer builds its own response from the pair,
/// and the `axum` feature's `IntoResponse` is just one such consumer.
pub fn openai_error_body(e: &ProxyError) -> (u16, serde_json::Value) {
    // Already OpenAI-shaped: the upstream's own error object, as received.
    if let ProxyError::ProviderStreamError { status, body, .. } = e
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(body)
        && value.get("error").is_some_and(|v| !v.is_null())
    {
        return (http_status_or_bad_gateway(*status), value);
    }
    let (status, error_type, message) = match e {
        ProxyError::Unauthorized(msg) => (401, "unauthorized", msg.clone()),
        ProxyError::Forbidden(msg) => (403, "forbidden", msg.clone()),
        ProxyError::InvalidRequest { message, .. } => {
            (400, "invalid_request_error", message.clone())
        }
        ProxyError::ModelNotFound(msg) => (404, "model_not_found", msg.clone()),
        ProxyError::RateLimited { message, .. } => (429, "rate_limited", message.clone()),
        ProxyError::BudgetExceeded { message, .. } => (429, "budget_exceeded", message.clone()),
        ProxyError::CircuitOpen(msg) => (502, "circuit_open", msg.clone()),
        ProxyError::ProviderError {
            status, message, ..
        }
        // Reached only if its frame was not an error object after all.
        | ProxyError::ProviderStreamError {
            status, message, ..
        } => (
            http_status_or_bad_gateway(*status),
            "provider_error",
            message.clone(),
        ),
        ProxyError::UpstreamTimeout(msg) => (504, "upstream_timeout", msg.clone()),
        ProxyError::StreamError(msg) => (500, "stream_error", msg.clone()),
        ProxyError::ConfigError(msg) => (500, "config_error", msg.clone()),
        ProxyError::SerializationError(e) => (400, "serialization_error", e.to_string()),
        ProxyError::HttpClientError(e) => {
            if e.is_timeout() {
                (504, "upstream_timeout", e.to_string())
            } else {
                (502, "http_client_error", e.to_string())
            }
        }
        ProxyError::AwsError(msg) => (502, "aws_error", msg.clone()),
        ProxyError::CredentialUnavailable { .. } => (503, "credential_unavailable", e.to_string()),
    };

    let mut body = json!({
        "error": {
            "message": message,
            "type": error_type,
            "code": status
        }
    });
    if let ProxyError::InvalidRequest { param, .. } = e {
        body["error"]["param"] = param.as_deref().into();
    }
    (status, body)
}

/// The `data:` payload of the terminal error event of an OpenAI chat
/// completion stream: an upstream's own in-band error frame, byte for byte,
/// and otherwise [`openai_error_body`] — the body a non-streaming request
/// failing the same way is served.
pub fn openai_stream_error_data(e: &ProxyError) -> String {
    match e {
        ProxyError::ProviderStreamError { body, .. } => body.clone(),
        _ => openai_error_body(e).1.to_string(),
    }
}

/// The `Retry-After` header value, in seconds, for the error's HTTP response.
/// Rounded up, so that a client never comes back too early.
pub fn retry_after_secs(e: &ProxyError) -> Option<u64> {
    match e {
        ProxyError::ProviderError {
            retry_after: Some(wait),
            ..
        }
        | ProxyError::RateLimited {
            retry_after: Some(wait),
            ..
        }
        | ProxyError::BudgetExceeded {
            retry_after: Some(wait),
            ..
        } => Some(wait.as_secs() + u64::from(wait.subsec_nanos() > 0)),
        _ => None,
    }
}

/// The `error.type` Anthropic's API uses for an HTTP status.
fn anthropic_error_type(status: u16) -> &'static str {
    match status {
        401 => "authentication_error",
        402 => "billing_error",
        403 => "permission_error",
        404 => "not_found_error",
        409 => "conflict_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        400..=499 => "invalid_request_error",
        504 => "timeout_error",
        529 => "overloaded_error",
        _ => "api_error",
    }
}

/// Maps every variant onto an Anthropic-shaped JSON error body —
/// `{"type":"error","error":{"type":…,"message":…}}` — plus the HTTP status.
///
/// Anthropic SDK clients branch on `error.type` (`authentication_error` vs
/// `permission_error` vs `overloaded_error` drive real retry behavior), so any
/// gateway exposing an Anthropic-native surface must emit exactly these strings.
/// Returning the status alongside the body lets the non-streaming response path
/// and the mid-stream SSE `error` event share one mapping.
pub fn anthropic_error_body(e: &ProxyError) -> (u16, serde_json::Value) {
    let (status, error_type, message) = match e {
        ProxyError::Unauthorized(msg) => (401, "authentication_error", msg.clone()),
        ProxyError::Forbidden(msg) => (403, "permission_error", msg.clone()),
        ProxyError::InvalidRequest { message, .. } => {
            (400, "invalid_request_error", message.clone())
        }
        ProxyError::ModelNotFound(msg) => (404, "not_found_error", msg.clone()),
        ProxyError::RateLimited { message: msg, .. }
        | ProxyError::BudgetExceeded { message: msg, .. } => (429, "rate_limit_error", msg.clone()),
        // 529 is Anthropic's "overloaded" status; 502 is the closest standard code.
        ProxyError::CircuitOpen(msg) => (502, "overloaded_error", msg.clone()),
        ProxyError::ProviderError {
            status, message, ..
        }
        | ProxyError::ProviderStreamError {
            status, message, ..
        } => {
            let status = http_status_or_bad_gateway(*status);
            (status, anthropic_error_type(status), message.clone())
        }
        ProxyError::UpstreamTimeout(msg) => (504, "timeout_error", msg.clone()),
        ProxyError::StreamError(msg) => (500, "api_error", msg.clone()),
        ProxyError::CredentialUnavailable { .. } => (503, "api_error", e.to_string()),
        ProxyError::HttpClientError(e) if e.is_timeout() => (504, "timeout_error", e.to_string()),
        // The upstream failed, not the gateway.
        ProxyError::HttpClientError(_) | ProxyError::AwsError(_) => {
            (502, "api_error", e.to_string())
        }
        other => (500, "api_error", other.to_string()),
    };

    (
        status,
        json!({
            "type": "error",
            "error": {
                "type": error_type,
                "message": message
            }
        }),
    )
}

/// Serves [`openai_error_body`] as an axum response.
///
/// Gated on the `axum` feature so the crate does not force a web-framework
/// version on consumers that only want the translation layer.
#[cfg(feature = "axum")]
impl IntoResponse for ProxyError {
    fn into_response(self) -> Response {
        let (status, body) = openai_error_body(&self);
        let status = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY);
        let retry_after = retry_after_secs(&self).map(|secs| [(RETRY_AFTER, secs.to_string())]);
        (status, retry_after, Json(body)).into_response()
    }
}

// The mapping functions are framework-free, so their tests are too — they run in
// the lean build and are the byte-identity contract both surfaces are held to.
#[cfg(test)]
mod body_tests {
    use super::*;

    fn provider_error(status: u16) -> ProxyError {
        ProxyError::ProviderError {
            provider: "anthropic".to_string(),
            status,
            message: "overloaded".to_string(),
            retry_after: None,
        }
    }

    /// The exact frame an OpenAI-compatible shim sends when it fails part-way.
    const SHIM_ERROR_FRAME: &str = r#"{"error":{"message":"Claude stopped after reaching the maximum number of turns without producing a reply","type":"server_error","code":null}}"#;

    fn provider_stream_error() -> ProxyError {
        ProxyError::ProviderStreamError {
            provider: "shim".to_string(),
            status: 502,
            message: "Claude stopped after reaching the maximum number of turns without producing a reply".to_string(),
            body: SHIM_ERROR_FRAME.to_string(),
        }
    }

    fn invalid_request() -> ProxyError {
        ProxyError::InvalidRequest {
            message: "bad".to_string(),
            param: Some("tools[0].type".to_string()),
        }
    }

    fn credential_unavailable() -> ProxyError {
        ProxyError::CredentialUnavailable {
            provider: "anthropic".to_string(),
            message: "denied".to_string(),
        }
    }

    fn serde_error() -> ProxyError {
        ProxyError::SerializationError(serde_json::from_str::<i32>("nope").unwrap_err())
    }

    /// A non-timeout `reqwest::Error`. `reqwest::Error` has no public
    /// constructor, so provoke a real one — connection refused on a closed
    /// loopback port is deterministic and needs no external network.
    async fn http_client_error() -> ProxyError {
        let err = reqwest::Client::new()
            .get("http://127.0.0.1:1/")
            .send()
            .await
            .expect_err("port 1 on loopback refuses connections");
        assert!(!err.is_timeout(), "expected a connect error, not a timeout");
        ProxyError::HttpClientError(err)
    }

    /// A timeout `reqwest::Error`, provoked by a listener that accepts the
    /// connection and then never answers.
    async fn http_timeout_error() -> ProxyError {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        // Hold the accepted socket open without writing a response.
        tokio::spawn(async move {
            let _held = listener.accept().await;
            std::future::pending::<()>().await;
        });

        let err = reqwest::Client::builder()
            .timeout(std::time::Duration::from_millis(100))
            .build()
            .unwrap()
            .get(format!("http://{addr}/"))
            .send()
            .await
            .expect_err("the server never responds");
        assert!(err.is_timeout(), "expected a timeout, got {err}");
        ProxyError::HttpClientError(err)
    }

    /// Every `ProxyError` variant, so the tables below cannot silently fall
    /// behind the enum: add a variant and the length assertions fail.
    const VARIANT_COUNT: usize = 16;

    // ── OpenAI shape ─────────────────────────────────────────────────────────

    #[test]
    fn openai_shape_covers_every_variant() {
        // (error, expected status, expected `error.type`)
        let cases: Vec<(ProxyError, u16, &str)> = vec![
            (ProxyError::Unauthorized("k".into()), 401, "unauthorized"),
            (ProxyError::Forbidden("k".into()), 403, "forbidden"),
            (invalid_request(), 400, "invalid_request_error"),
            (
                ProxyError::ModelNotFound("m".into()),
                404,
                "model_not_found",
            ),
            (
                ProxyError::RateLimited {
                    message: "r".into(),
                    retry_after: None,
                },
                429,
                "rate_limited",
            ),
            (
                ProxyError::BudgetExceeded {
                    message: "b".into(),
                    retry_after: None,
                },
                429,
                "budget_exceeded",
            ),
            (ProxyError::CircuitOpen("c".into()), 502, "circuit_open"),
            (provider_error(503), 503, "provider_error"),
            (
                ProxyError::UpstreamTimeout("t".into()),
                504,
                "upstream_timeout",
            ),
            (ProxyError::StreamError("s".into()), 500, "stream_error"),
            (ProxyError::ConfigError("c".into()), 500, "config_error"),
            (serde_error(), 400, "serialization_error"),
            (ProxyError::AwsError("a".into()), 502, "aws_error"),
            (credential_unavailable(), 503, "credential_unavailable"),
        ];

        assert_eq!(
            cases.len(),
            VARIANT_COUNT - 2,
            "every variant except HttpClientError (covered separately, it branches) \
             and ProviderStreamError (forwarded as received, covered separately)"
        );

        for (err, want_status, want_type) in cases {
            let (status, body) = openai_error_body(&err);
            assert_eq!(status, want_status, "status for {want_type}");
            assert_eq!(body["error"]["type"], want_type);
            // `code` mirrors the HTTP status — clients read it instead of the header.
            assert_eq!(body["error"]["code"], want_status);
            assert!(
                body["error"]["message"].is_string(),
                "message present for {want_type}"
            );
        }
    }

    #[test]
    fn openai_shape_names_the_param_of_an_invalid_request() {
        let (_, body) = openai_error_body(&invalid_request());
        assert_eq!(body["error"]["param"], "tools[0].type");
        let (_, body) = openai_error_body(&ProxyError::InvalidRequest {
            message: "bad".into(),
            param: None,
        });
        assert!(body["error"]["param"].is_null());
        // Other variants keep their exact pre-existing shape: no `param`.
        let (_, body) = openai_error_body(&ProxyError::Forbidden("k".into()));
        assert!(body["error"].get("param").is_none());
    }

    #[test]
    fn openai_shape_forwards_an_upstream_stream_error_as_received() {
        let (status, body) = openai_error_body(&provider_stream_error());
        assert_eq!(status, 502);
        assert_eq!(
            body,
            serde_json::from_str::<serde_json::Value>(SHIM_ERROR_FRAME).unwrap()
        );
        // The stream event carries the frame byte for byte.
        assert_eq!(
            openai_stream_error_data(&provider_stream_error()),
            SHIM_ERROR_FRAME
        );
        // Anything else is the non-streaming body.
        let e = ProxyError::StreamError("cut".into());
        assert_eq!(
            openai_stream_error_data(&e),
            openai_error_body(&e).1.to_string()
        );
    }

    #[test]
    fn anthropic_shape_uses_the_upstream_message_of_a_stream_error() {
        let (_, body) = anthropic_error_body(&provider_stream_error());
        assert_eq!(
            body["error"]["message"],
            "Claude stopped after reaching the maximum number of turns without producing a reply"
        );
    }

    #[test]
    fn openai_shape_carries_the_message_verbatim() {
        let (_, body) = openai_error_body(&ProxyError::Forbidden("test msg".into()));
        assert_eq!(body["error"]["message"], "test msg");
    }

    // ── Anthropic shape ──────────────────────────────────────────────────────

    #[test]
    fn anthropic_shape_covers_every_variant() {
        let cases: Vec<(ProxyError, u16, &str)> = vec![
            (
                ProxyError::Unauthorized("k".into()),
                401,
                "authentication_error",
            ),
            (ProxyError::Forbidden("k".into()), 403, "permission_error"),
            (invalid_request(), 400, "invalid_request_error"),
            (
                ProxyError::ModelNotFound("m".into()),
                404,
                "not_found_error",
            ),
            (
                ProxyError::RateLimited {
                    message: "r".into(),
                    retry_after: None,
                },
                429,
                "rate_limit_error",
            ),
            (
                ProxyError::BudgetExceeded {
                    message: "b".into(),
                    retry_after: None,
                },
                429,
                "rate_limit_error",
            ),
            (ProxyError::CircuitOpen("c".into()), 502, "overloaded_error"),
            (provider_error(503), 503, "api_error"),
            (provider_stream_error(), 502, "api_error"),
            (
                ProxyError::UpstreamTimeout("t".into()),
                504,
                "timeout_error",
            ),
            (ProxyError::StreamError("s".into()), 500, "api_error"),
            (credential_unavailable(), 503, "api_error"),
            // The catch-all arm: everything else is a 500 api_error.
            (ProxyError::ConfigError("c".into()), 500, "api_error"),
            (serde_error(), 500, "api_error"),
            (ProxyError::AwsError("a".into()), 502, "api_error"),
        ];

        assert_eq!(
            cases.len(),
            VARIANT_COUNT - 1,
            "every variant except HttpClientError (covered separately, it branches)"
        );

        for (err, want_status, want_type) in cases {
            let (status, body) = anthropic_error_body(&err);
            assert_eq!(status, want_status, "status for {err}");
            assert_eq!(body["type"], "error", "envelope for {err}");
            assert_eq!(body["error"]["type"], want_type, "type for {err}");
            assert!(body["error"]["message"].is_string(), "message for {err}");
        }
    }

    #[test]
    fn anthropic_shape_uses_the_upstream_message_for_provider_errors() {
        // Not the full `Display` (which would prefix "Provider error from …") —
        // clients see what the upstream said.
        let (_, body) = anthropic_error_body(&provider_error(503));
        assert_eq!(body["error"]["message"], "overloaded");
    }

    /// SDK clients branch on `error.type`, so an upstream's 429 must read as a
    /// rate limit.
    #[test]
    fn anthropic_shape_derives_the_type_from_the_upstream_status() {
        for (status, want) in [
            (400, "invalid_request_error"),
            (401, "authentication_error"),
            (402, "billing_error"),
            (403, "permission_error"),
            (404, "not_found_error"),
            (409, "conflict_error"),
            (413, "request_too_large"),
            (422, "invalid_request_error"),
            (429, "rate_limit_error"),
            (500, "api_error"),
            (503, "api_error"),
            (504, "timeout_error"),
            (529, "overloaded_error"),
        ] {
            let (served, body) = anthropic_error_body(&provider_error(status));
            assert_eq!(served, status);
            assert_eq!(body["error"]["type"], want, "{status}");
        }
    }

    #[test]
    fn retry_after_is_whole_seconds_rounded_up() {
        let with = |wait| ProxyError::ProviderError {
            provider: "p".into(),
            status: 429,
            message: "slow down".into(),
            retry_after: wait,
        };
        assert_eq!(retry_after_secs(&with(None)), None);
        for (millis, want) in [(0, 0), (1, 1), (2000, 2), (2001, 3)] {
            let retry_after = Some(Duration::from_millis(millis));
            let message = String::new();
            for e in [
                with(retry_after),
                ProxyError::RateLimited {
                    message: message.clone(),
                    retry_after,
                },
                ProxyError::BudgetExceeded {
                    message,
                    retry_after,
                },
            ] {
                assert_eq!(retry_after_secs(&e), Some(want), "{e:?}");
            }
        }
    }

    #[test]
    fn anthropic_shape_omits_the_openai_code_field() {
        let (_, body) = anthropic_error_body(&ProxyError::Forbidden("k".into()));
        assert!(
            body["error"].get("code").is_none(),
            "Anthropic's shape has no `code`: {body}"
        );
    }

    // ── HttpClientError: the only variant whose mapping branches ─────────────

    #[tokio::test]
    async fn http_client_error_maps_by_timeout_on_the_openai_shape() {
        let (status, body) = openai_error_body(&http_client_error().await);
        assert_eq!(status, 502);
        assert_eq!(body["error"]["type"], "http_client_error");

        let (status, body) = openai_error_body(&http_timeout_error().await);
        assert_eq!(
            status, 504,
            "a timeout is a gateway timeout, not a bad gateway"
        );
        assert_eq!(body["error"]["type"], "upstream_timeout");
    }

    #[tokio::test]
    async fn http_client_error_has_the_same_status_on_the_anthropic_shape() {
        for (err, want, want_type) in [
            (http_client_error().await, 502, "api_error"),
            (http_timeout_error().await, 504, "timeout_error"),
        ] {
            let (status, body) = anthropic_error_body(&err);
            assert_eq!(status, want);
            assert_eq!(body["error"]["type"], want_type);
        }
    }

    #[tokio::test]
    async fn a_converted_reqwest_error_does_not_name_the_upstream() {
        for (err, timeout) in [
            (http_client_error().await, false),
            (http_timeout_error().await, true),
        ] {
            let ProxyError::HttpClientError(raw) = err else {
                unreachable!()
            };
            assert!(raw.to_string().contains("127.0.0.1"), "{raw}");
            let converted = ProxyError::from(raw);
            assert_eq!(
                matches!(converted, ProxyError::UpstreamTimeout(_)),
                timeout,
                "{converted:?}"
            );
            for body in [
                openai_error_body(&converted).1,
                anthropic_error_body(&converted).1,
            ] {
                assert!(!body.to_string().contains("127.0.0.1"), "{body}");
            }
        }
    }

    // ── Status handling, shared by both shapes ───────────────────────────────

    #[test]
    fn provider_error_passes_its_own_status_through() {
        for status in [400u16, 429, 503, 999] {
            assert_eq!(openai_error_body(&provider_error(status)).0, status);
            assert_eq!(anthropic_error_body(&provider_error(status)).0, status);
        }
    }

    #[test]
    fn provider_error_with_an_impossible_status_falls_back_to_502() {
        // `StatusCode::from_u16` accepts 100..=999; the guard must reject the rest
        // exactly as the axum layer did when it owned this decision.
        for status in [0u16, 42, 1000, u16::MAX] {
            assert_eq!(
                openai_error_body(&provider_error(status)).0,
                502,
                "openai fallback for {status}"
            );
            assert_eq!(
                anthropic_error_body(&provider_error(status)).0,
                502,
                "anthropic fallback for {status}"
            );
        }
    }
}

// Every test here asserts on the HTTP mapping, so the module follows the impl.
#[cfg(all(test, feature = "axum"))]
mod tests {
    use super::*;
    use axum::body::to_bytes;

    #[tokio::test]
    async fn retry_after_is_sent_with_the_response() {
        for (wait, want) in [(None, None), (Some(Duration::from_secs(30)), Some("30"))] {
            let resp = ProxyError::ProviderError {
                provider: "p".into(),
                status: 429,
                message: "slow down".into(),
                retry_after: wait,
            }
            .into_response();
            let sent = resp.headers().get(RETRY_AFTER);
            assert_eq!(sent.map(|v| v.to_str().unwrap()), want);
        }
    }

    async fn response_parts(err: ProxyError) -> (u16, serde_json::Value) {
        let resp = err.into_response();
        let status = resp.status().as_u16();
        let body_bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
        let json: serde_json::Value = serde_json::from_slice(&body_bytes).unwrap();
        (status, json)
    }

    #[tokio::test]
    async fn unauthorized_is_401() {
        let (status, json) = response_parts(ProxyError::Unauthorized("bad key".into())).await;
        assert_eq!(status, 401);
        assert_eq!(json["error"]["type"], "unauthorized");
        assert_eq!(json["error"]["code"], 401);
    }

    #[tokio::test]
    async fn forbidden_is_403() {
        let (status, json) = response_parts(ProxyError::Forbidden("no access".into())).await;
        assert_eq!(status, 403);
        assert_eq!(json["error"]["type"], "forbidden");
        assert_eq!(json["error"]["code"], 403);
    }

    #[tokio::test]
    async fn model_not_found_is_404() {
        let (status, json) = response_parts(ProxyError::ModelNotFound("gpt-5".into())).await;
        assert_eq!(status, 404);
        assert_eq!(json["error"]["type"], "model_not_found");
    }

    #[tokio::test]
    async fn rate_limited_is_429() {
        let (status, json) = response_parts(ProxyError::RateLimited {
            message: "slow down".into(),
            retry_after: None,
        })
        .await;
        assert_eq!(status, 429);
        assert_eq!(json["error"]["type"], "rate_limited");
    }

    #[tokio::test]
    async fn circuit_open_is_502() {
        let (status, json) = response_parts(ProxyError::CircuitOpen("open".into())).await;
        assert_eq!(status, 502);
        assert_eq!(json["error"]["type"], "circuit_open");
    }

    #[tokio::test]
    async fn provider_error_uses_its_own_status() {
        let err = ProxyError::ProviderError {
            provider: "anthropic".to_string(),
            status: 503,
            message: "overloaded".to_string(),
            retry_after: None,
        };
        let (status, json) = response_parts(err).await;
        assert_eq!(status, 503);
        assert_eq!(json["error"]["type"], "provider_error");
        assert_eq!(json["error"]["message"], "overloaded");
    }

    #[tokio::test]
    async fn upstream_timeout_is_504() {
        let (status, json) = response_parts(ProxyError::UpstreamTimeout("timed out".into())).await;
        assert_eq!(status, 504);
        assert_eq!(json["error"]["type"], "upstream_timeout");
    }

    #[tokio::test]
    async fn stream_error_is_500() {
        let (status, json) = response_parts(ProxyError::StreamError("broken pipe".into())).await;
        assert_eq!(status, 500);
        assert_eq!(json["error"]["type"], "stream_error");
    }

    #[tokio::test]
    async fn config_error_is_500() {
        let (status, json) = response_parts(ProxyError::ConfigError("bad config".into())).await;
        assert_eq!(status, 500);
        assert_eq!(json["error"]["type"], "config_error");
    }

    #[tokio::test]
    async fn aws_error_is_502() {
        let (status, json) = response_parts(ProxyError::AwsError("bedrock down".into())).await;
        assert_eq!(status, 502);
        assert_eq!(json["error"]["type"], "aws_error");
    }

    #[tokio::test]
    async fn error_body_has_message_field() {
        let (_, json) = response_parts(ProxyError::Forbidden("test msg".into())).await;
        assert_eq!(json["error"]["message"], "test msg");
    }

    #[tokio::test]
    async fn provider_error_invalid_status_falls_back_to_502() {
        // StatusCode::from_u16 requires 100-999; values outside this range are invalid.
        // axum's StatusCode::from_u16(0) returns Err, so our code falls back to 502.
        let err = ProxyError::ProviderError {
            provider: "test".to_string(),
            status: 0, // truly invalid — triggers the unwrap_or(BAD_GATEWAY) fallback
            message: "weird".to_string(),
            retry_after: None,
        };
        let (status, _) = response_parts(err).await;
        assert_eq!(status, 502);
    }
}
