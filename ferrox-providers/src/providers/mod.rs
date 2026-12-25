#[cfg(feature = "anthropic")]
pub mod anthropic;
#[cfg(any(feature = "anthropic", feature = "bedrock"))]
pub mod anthropic_events;
#[cfg(feature = "anthropic")]
mod anthropic_federation;
#[cfg(feature = "bedrock")]
pub mod bedrock;
#[cfg(any(feature = "anthropic", feature = "bedrock"))]
mod claude_model;
#[cfg(feature = "gemini")]
pub mod gemini;
#[cfg(feature = "openai")]
pub mod openai;
#[cfg(any(
    feature = "anthropic",
    feature = "bedrock",
    feature = "gemini",
    feature = "openai"
))]
mod stream_limits;

use std::collections::HashMap;
use std::sync::Arc;
#[cfg(any(
    feature = "anthropic",
    feature = "bedrock",
    feature = "gemini",
    feature = "openai"
))]
use std::time::Duration;

use anyhow::Context;
use async_trait::async_trait;
use eventsource_stream::{EventStreamError, Eventsource};
use futures::stream::{BoxStream, StreamExt, TryStreamExt};
use reqwest::Response;
use serde_json::{Map, Value};

use crate::anthropic_types::{NativeAnthropicResponse, NativeAnthropicStream};
use crate::config::{DefaultsConfig, ProviderConfig, ProviderType};
use crate::error::ProxyError;
use crate::responses_types::{NativeResponse, NativeResponsesStream};
use crate::types::{ChatCompletionChunk, ChatCompletionRequest, ChatCompletionResponse};

// ── ProviderAdapter trait ────────────────────────────────────────────────────

pub type ProviderStream = BoxStream<'static, Result<ChatCompletionChunk, ProxyError>>;

/// What a provider's self-renewing credential has done so far, for metrics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialStats {
    /// Token exchanges per result. Every result is listed, also at zero.
    pub exchanges: Vec<(&'static str, u64)>,
    /// Unix time, in seconds, the current token expires at. `None` until one
    /// has been obtained.
    pub expires_at: Option<u64>,
}

#[async_trait]
pub trait ProviderAdapter: Send + Sync {
    fn name(&self) -> &str;

    /// Figures on a credential the adapter obtains and renews itself. `None`
    /// for a provider that does not, such as one with a static key.
    fn credential_stats(&self) -> Option<CredentialStats> {
        None
    }

    async fn chat(
        &self,
        req: &ChatCompletionRequest,
        model_id: &str,
    ) -> Result<ChatCompletionResponse, ProxyError>;

    async fn chat_stream(
        &self,
        req: &ChatCompletionRequest,
        model_id: &str,
    ) -> Result<ProviderStream, ProxyError>;

    /// Whether this provider takes a Responses API body as-is
    /// ([`responses`](Self::responses) / [`responses_stream`](Self::responses_stream))
    /// instead of the Chat Completions translation. Off unless the provider
    /// is configured with `responses: native`.
    fn supports_native_responses(&self) -> bool {
        false
    }

    /// Forward a Responses API request body (a JSON object) to the provider's
    /// own `/responses`, overriding only `model` with `model_id`.
    async fn responses(
        &self,
        _body: &Map<String, Value>,
        _model_id: &str,
    ) -> Result<NativeResponse, ProxyError> {
        Err(native_responses_unsupported(self.name()))
    }

    /// Streaming [`responses`](Self::responses): the upstream's SSE events,
    /// forwarded verbatim.
    async fn responses_stream(
        &self,
        _body: &Map<String, Value>,
        _model_id: &str,
    ) -> Result<NativeResponsesStream, ProxyError> {
        Err(native_responses_unsupported(self.name()))
    }

    /// Whether this provider speaks the Anthropic Messages protocol itself, so
    /// an `/anthropic/v1/messages` request can be answered with the upstream's
    /// own response ([`anthropic_messages`](Self::anthropic_messages) /
    /// [`anthropic_messages_stream`](Self::anthropic_messages_stream)) rather
    /// than one rebuilt from the Chat Completions translation.
    fn supports_native_anthropic(&self) -> bool {
        false
    }

    /// Send an Anthropic Messages request (`req.raw_anthropic_body`) and return
    /// the upstream's answer as it came.
    async fn anthropic_messages(
        &self,
        _req: &ChatCompletionRequest,
        _model_id: &str,
    ) -> Result<NativeAnthropicResponse, ProxyError> {
        Err(native_anthropic_unsupported(self.name()))
    }

    /// Streaming [`anthropic_messages`](Self::anthropic_messages): the
    /// upstream's SSE events, forwarded verbatim.
    async fn anthropic_messages_stream(
        &self,
        _req: &ChatCompletionRequest,
        _model_id: &str,
    ) -> Result<NativeAnthropicStream, ProxyError> {
        Err(native_anthropic_unsupported(self.name()))
    }
}

/// Callers check [`ProviderAdapter::supports_native_responses`] first, so
/// reaching a default `responses*` method is a gateway bug, not a client error.
fn native_responses_unsupported(provider: &str) -> ProxyError {
    ProxyError::ConfigError(format!(
        "provider '{provider}' does not support native /responses"
    ))
}

/// Callers check [`ProviderAdapter::supports_native_anthropic`] first, so
/// reaching a default `anthropic_messages*` method is a gateway bug.
fn native_anthropic_unsupported(provider: &str) -> ProxyError {
    ProxyError::ConfigError(format!(
        "provider '{provider}' does not support native Anthropic Messages"
    ))
}

// ── Registry ─────────────────────────────────────────────────────────────────

pub type ProviderRegistry = HashMap<String, Arc<dyn ProviderAdapter>>;

pub async fn build_registry(
    providers: &[ProviderConfig],
    defaults: &DefaultsConfig,
) -> Result<ProviderRegistry, anyhow::Error> {
    let mut registry = ProviderRegistry::new();

    for cfg in providers {
        let adapter: Arc<dyn ProviderAdapter> = match cfg.provider_type {
            #[cfg(feature = "anthropic")]
            ProviderType::Anthropic => Arc::new(
                anthropic::AnthropicAdapter::new(cfg, defaults).with_context(|| {
                    format!("Failed to build Anthropic provider '{}'", cfg.name)
                })?,
            ),
            #[cfg(feature = "openai")]
            ProviderType::OpenAI | ProviderType::Glm => Arc::new(
                openai::OpenAIAdapter::new(cfg, defaults)
                    .with_context(|| format!("Failed to build OpenAI provider '{}'", cfg.name))?,
            ),
            #[cfg(feature = "gemini")]
            ProviderType::Gemini => Arc::new(
                gemini::GeminiAdapter::new(cfg, defaults)
                    .with_context(|| format!("Failed to build Gemini provider '{}'", cfg.name))?,
            ),
            #[cfg(feature = "bedrock")]
            ProviderType::Bedrock => Arc::new(
                bedrock::BedrockAdapter::new(cfg, defaults)
                    .await
                    .with_context(|| format!("Failed to build Bedrock provider '{}'", cfg.name))?,
            ),

            // A provider type whose adapter was compiled out. Fails at registry
            // build time with an actionable message rather than at the call site.
            #[allow(unreachable_patterns)]
            ref other => anyhow::bail!(
                "provider '{}' has type {:?}, but ferrox-providers was built without the \
                 corresponding feature — enable it to use this provider",
                cfg.name,
                other
            ),
        };
        registry.insert(cfg.name.clone(), adapter);
    }

    Ok(registry)
}

// ── HTTP utilities ───────────────────────────────────────────────────────────

/// Send `request` to `provider`; see [`check_status`] for an error status.
///
/// `ttfb` limits the wait for the response to start. Pass it for a streaming
/// request only: any other response starts once the whole answer is ready.
#[cfg(any(feature = "gemini", feature = "openai"))]
async fn send_checked(
    provider: &str,
    request: reqwest::RequestBuilder,
    ttfb: Option<Duration>,
    idle: Option<Duration>,
) -> Result<Response, ProxyError> {
    let resp = stream_limits::start_within(ttfb, request.send()).await?;
    check_status(provider, resp, idle).await
}

/// `resp`, or for an HTTP error status a [`ProxyError::ProviderError`] carrying
/// the upstream's `Retry-After` and body: what arrived of it within `idle`,
/// since the status is known and a provider that stalls must not hold the
/// request.
#[cfg(any(feature = "anthropic", feature = "gemini", feature = "openai"))]
async fn check_status(
    provider: &str,
    mut resp: Response,
    idle: Option<Duration>,
) -> Result<Response, ProxyError> {
    let status = resp.status().as_u16();
    if status < 400 {
        return Ok(resp);
    }
    let retry_after = resp
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|v| parse_retry_after(v.to_str().ok()?));
    let mut body = Vec::new();
    // Neither a timeout nor a broken connection hides the status.
    let _ = stream_limits::next_within(idle, async {
        while let Ok(Some(chunk)) = resp.chunk().await {
            body.extend_from_slice(&chunk);
        }
    })
    .await;
    Err(ProxyError::ProviderError {
        provider: provider.to_string(),
        status,
        message: String::from_utf8_lossy(&body).into_owned(),
        retry_after,
    })
}

/// A `Retry-After` value: a number of seconds or an HTTP date, which in the
/// past means no wait. `None` when it is neither.
#[cfg(any(
    feature = "anthropic",
    feature = "bedrock",
    feature = "gemini",
    feature = "openai"
))]
fn parse_retry_after(value: &str) -> Option<Duration> {
    let value = value.trim();
    if let Ok(secs) = value.parse() {
        return Some(Duration::from_secs(secs));
    }
    let until = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    let wait = until.signed_duration_since(chrono::Utc::now());
    Some(wait.to_std().unwrap_or_default())
}

/// Parse a raw byte stream from an HTTP response into `(event_type, data)` pairs.
///
/// Uses `eventsource-stream` for spec-compliant SSE parsing, including correct
/// handling of chunk boundaries that span multi-byte UTF-8 characters.
///
/// The `event_type` is `Some(name)` when an explicit `event:` field was present
/// in the SSE frame, or `None` when the default "message" type applies.
pub fn parse_sse_stream(
    response: Response,
) -> impl futures::Stream<Item = Result<(Option<String>, String), ProxyError>> + Send + 'static {
    parse_sse(response.bytes_stream().map_err(without_url))
}

/// [`parse_sse_stream`], ended by an error once the upstream sends nothing for
/// `idle`. Any bytes count as activity, keep-alive comments and pings included.
#[cfg(any(feature = "anthropic", feature = "gemini", feature = "openai"))]
fn parse_sse_stream_within(
    response: Response,
    idle: Option<Duration>,
) -> impl futures::Stream<Item = Result<(Option<String>, String), ProxyError>> + Send + 'static {
    parse_sse(stream_limits::limit_idle(
        response.bytes_stream().map_err(without_url),
        idle,
    ))
}

fn without_url(e: reqwest::Error) -> ProxyError {
    ProxyError::StreamError(e.without_url().to_string())
}

fn parse_sse(
    bytes: impl futures::Stream<Item = Result<bytes::Bytes, ProxyError>> + Send + 'static,
) -> impl futures::Stream<Item = Result<(Option<String>, String), ProxyError>> + Send + 'static {
    bytes.eventsource().map(|result| {
        result
            .map(|event| {
                // eventsource-stream uses "message" as the default event name
                // (per the SSE spec) when no `event:` field is present.
                // Normalise back to None to preserve the existing adapter API.
                let event_type = if event.event == "message" {
                    None
                } else {
                    Some(event.event)
                };
                (event_type, event.data)
            })
            .map_err(|e| match e {
                EventStreamError::Transport(e) => e,
                e => ProxyError::StreamError(e.to_string()),
            })
    })
}

#[cfg(all(
    test,
    feature = "anthropic",
    feature = "bedrock",
    feature = "gemini",
    feature = "openai"
))]
mod retry_after_tests {
    use wiremock::{Mock, MockServer, ResponseTemplate, matchers::any};

    use super::*;

    #[test]
    fn retry_after_is_seconds_or_a_date() {
        assert_eq!(parse_retry_after(" 30 "), Some(Duration::from_secs(30)));
        assert_eq!(parse_retry_after("0"), Some(Duration::ZERO));
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(Duration::ZERO)
        );
        let in_an_hour = chrono::Utc::now() + chrono::Duration::hours(1);
        let date = in_an_hour.format("%a, %d %b %Y %H:%M:%S GMT").to_string();
        let wait = parse_retry_after(&date).unwrap().as_secs();
        assert!((3500..=3600).contains(&wait), "{date}: {wait}");
        for invalid in ["", "-1", "1.5", "soon"] {
            assert_eq!(parse_retry_after(invalid), None, "{invalid:?}");
        }
    }

    #[tokio::test]
    async fn every_http_adapter_keeps_retry_after() {
        let server = MockServer::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "7"))
            .mount(&server)
            .await;
        let request = serde_json::from_value(serde_json::json!({
            "model": "m", "messages": [{"role": "user", "content": "hi"}]
        }))
        .unwrap();
        for kind in ["anthropic", "gemini", "openai"] {
            let config = serde_json::from_value(serde_json::json!({
                "name": kind, "type": kind, "api_key": "k", "base_url": server.uri()
            }))
            .unwrap();
            let registry = build_registry(&[config], &DefaultsConfig::default())
                .await
                .unwrap();
            match registry[kind].chat(&request, "m").await {
                Err(ProxyError::ProviderError { retry_after, .. }) => {
                    assert_eq!(retry_after, Some(Duration::from_secs(7)), "{kind}");
                }
                other => panic!("{kind}: {other:?}"),
            }
        }
    }
}
