//! `/anthropic/v1/messages` served by a `type: anthropic` provider: the
//! upstream's own answer is passed through (thinking signatures,
//! `redacted_thinking`, block boundaries), with only `model` set by the
//! gateway, while usage, failover and stream errors work as on the translated
//! path.

use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tower::ServiceExt as _;

use crate::config::Config;
use crate::error::ProxyError;
use crate::event_dispatcher::{EventDispatcher, TokenUsageEvent};
use crate::providers::{ProviderAdapter, ProviderStream};
use crate::state::AppState;
use crate::types::{ChatCompletionChunk, ChatCompletionRequest, ChatCompletionResponse};
use crate::usage_writer::{UsageEvent, UsageWriter};

const KEY: &str = "sk-anthropic-native-test";
/// The `model_id` the alias routes to, which the response reports.
const MODEL_ID: &str = "claude-up";

// ── Upstream answers ─────────────────────────────────────────────────────────

/// A thinking and tool-use answer: two signed thinking blocks (never to be
/// joined), a `redacted_thinking` block, text and a tool call.
fn thinking_message() -> Value {
    json!({
        "id": "msg_up_1",
        "type": "message",
        "role": "assistant",
        "model": "claude-up-20260101",
        "content": [
            {"type": "thinking", "thinking": "First, the weather.", "signature": "sig-one"},
            {"type": "redacted_thinking", "data": "EmwKAhgBEgy3va3pzix"},
            {"type": "thinking", "thinking": "Then the tool.", "signature": "sig-two"},
            {"type": "text", "text": "Let me check."},
            {"type": "tool_use", "id": "toolu_1", "name": "weather", "input": {"city": "Oslo"}}
        ],
        "stop_reason": "tool_use",
        "stop_sequence": null,
        "usage": {"input_tokens": 20, "output_tokens": 9,
                  "cache_creation_input_tokens": 0, "cache_read_input_tokens": 3}
    })
}

/// The same answer as an Anthropic event stream.
fn thinking_events() -> Vec<(&'static str, Value)> {
    vec![
        (
            "message_start",
            json!({"type": "message_start", "message": {
                "id": "msg_up_1", "type": "message", "role": "assistant",
                "model": "claude-up-20260101", "content": [], "stop_reason": null,
                "stop_sequence": null,
                "usage": {"input_tokens": 20, "output_tokens": 1,
                          "cache_read_input_tokens": 3}}}),
        ),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        ),
        ("ping", json!({"type": "ping"})),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "thinking_delta", "thinking": "First, the weather."}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "signature_delta", "signature": "sig-one"}}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 1,
                   "content_block": {"type": "redacted_thinking", "data": "EmwKAhgBEgy3va3pzix"}}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 1}),
        ),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 2,
                   "content_block": {"type": "thinking", "thinking": "", "signature": ""}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 2,
                   "delta": {"type": "thinking_delta", "thinking": "Then the tool."}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 2,
                   "delta": {"type": "signature_delta", "signature": "sig-two"}}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 2}),
        ),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 3,
                   "content_block": {"type": "tool_use", "id": "toolu_1",
                                     "name": "weather", "input": {}}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 3,
                   "delta": {"type": "input_json_delta", "partial_json": "{\"city\":\"Oslo\"}"}}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 3}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta",
                   "delta": {"stop_reason": "tool_use", "stop_sequence": null},
                   "usage": {"output_tokens": 9}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ]
}

/// An Anthropic-compatible upstream (Z.AI/GLM shape): thinking without any
/// signature, and the prompt tokens only on the trailing `message_delta`.
fn unsigned_message() -> Value {
    json!({
        "id": "msg_glm", "type": "message", "role": "assistant", "model": "glm-up",
        "content": [
            {"type": "thinking", "thinking": "hmm"},
            {"type": "text", "text": "Hi"}
        ],
        "stop_reason": "end_turn", "stop_sequence": null,
        "usage": {"input_tokens": 47, "output_tokens": 2}
    })
}

fn unsigned_events() -> Vec<(&'static str, Value)> {
    vec![
        (
            "message_start",
            json!({"type": "message_start", "message": {
                "id": "msg_glm", "type": "message", "role": "assistant", "model": "glm-up",
                "content": [], "usage": {"input_tokens": 0, "output_tokens": 0}}}),
        ),
        (
            "content_block_start",
            json!({"type": "content_block_start", "index": 0,
                   "content_block": {"type": "thinking", "thinking": ""}}),
        ),
        (
            "content_block_delta",
            json!({"type": "content_block_delta", "index": 0,
                   "delta": {"type": "thinking_delta", "thinking": "hmm"}}),
        ),
        (
            "content_block_stop",
            json!({"type": "content_block_stop", "index": 0}),
        ),
        (
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"},
                   "usage": {"input_tokens": 47, "output_tokens": 2}}),
        ),
        ("message_stop", json!({"type": "message_stop"})),
    ]
}

fn sse_body(events: &[(&str, Value)]) -> String {
    events
        .iter()
        .map(|(name, data)| format!("event: {name}\ndata: {data}\n\n"))
        .collect()
}

// ── Mock Anthropic upstream ──────────────────────────────────────────────────

/// What the mock answers: a status, and for a 200 the JSON message and the
/// SSE body (served when the request asks for a stream).
#[derive(Clone)]
struct Answer {
    status: u16,
    json: Value,
    sse: String,
}

impl Answer {
    fn ok(json: Value, events: &[(&str, Value)]) -> Self {
        Self {
            status: 200,
            json,
            sse: sse_body(events),
        }
    }

    fn status(status: u16) -> Self {
        Self {
            status,
            json: json!({"type": "error",
                         "error": {"type": "overloaded_error", "message": "busy"}}),
            sse: String::new(),
        }
    }
}

/// Each request body the mock upstream received.
type Seen = Arc<Mutex<Vec<Value>>>;

struct MockUpstream {
    base_url: String,
    seen: Seen,
}

async fn mock_upstream(answer: Answer) -> MockUpstream {
    use axum::extract::State as S;

    let seen: Seen = Arc::default();
    let app = axum::Router::new()
        .route(
            "/v1/messages",
            axum::routing::post(move |S(seen): S<Seen>, body: axum::body::Bytes| {
                let answer = answer.clone();
                async move {
                    let body: Value = serde_json::from_slice(&body).unwrap();
                    let stream = body["stream"] == true;
                    seen.lock().unwrap().push(body);
                    let status = StatusCode::from_u16(answer.status).unwrap();
                    if stream && status.is_success() {
                        (status, [("content-type", "text/event-stream")], answer.sse)
                    } else {
                        (
                            status,
                            [("content-type", "application/json")],
                            answer.json.to_string(),
                        )
                    }
                }
            }),
        )
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    MockUpstream {
        base_url: format!("http://{addr}"),
        seen,
    }
}

// ── A translate-only fallback ────────────────────────────────────────────────

/// A non-Anthropic provider: answers "Hello" (11 prompt / 7 completion).
struct OkProvider;

#[async_trait]
impl ProviderAdapter for OkProvider {
    fn name(&self) -> &str {
        "ok"
    }

    async fn chat(
        &self,
        _req: &ChatCompletionRequest,
        model_id: &str,
    ) -> Result<ChatCompletionResponse, ProxyError> {
        Ok(serde_json::from_value(json!({
            "id": "chatcmpl-1", "object": "chat.completion", "created": 1, "model": model_id,
            "choices": [{"index": 0, "finish_reason": "stop",
                         "message": {"role": "assistant", "content": "Hello"}}],
            "usage": {"prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18}
        }))
        .unwrap())
    }

    async fn chat_stream(
        &self,
        _req: &ChatCompletionRequest,
        model_id: &str,
    ) -> Result<ProviderStream, ProxyError> {
        let chunk = |delta: Value, finish: Option<&str>, usage: Option<Value>| {
            serde_json::from_value::<ChatCompletionChunk>(json!({
                "id": "chatcmpl-1", "object": "chat.completion.chunk", "created": 1,
                "model": model_id,
                "choices": [{"index": 0, "delta": delta, "finish_reason": finish}],
                "usage": usage
            }))
            .unwrap()
        };
        let chunks = vec![
            Ok(chunk(
                json!({"role": "assistant", "content": "Hello"}),
                None,
                None,
            )),
            Ok(chunk(json!({}), Some("stop"), None)),
            Ok(chunk(
                json!({}),
                None,
                Some(json!({"prompt_tokens": 11, "completion_tokens": 7, "total_tokens": 18})),
            )),
        ];
        Ok(Box::pin(futures::stream::iter(chunks)))
    }
}

// ── Gateway harness ──────────────────────────────────────────────────────────

struct Harness {
    app: axum::Router,
    usage_rx: mpsc::Receiver<UsageEvent>,
    events_rx: mpsc::Receiver<TokenUsageEvent>,
}

/// A gateway whose `anthropic` provider is a real `type: anthropic` adapter
/// pointed at `upstream`, next to the translate-only `ok` mock. `routing` is
/// the alias's routing block. Unique aliases per test keep the global
/// Prometheus statics apart.
async fn harness(alias: &str, routing: Value, upstream: &MockUpstream) -> Harness {
    let config: Config = serde_json::from_value(json!({
        "defaults": {"retry": {"max_attempts": 1, "initial_backoff_ms": 1,
                               "max_backoff_ms": 1, "jitter": false}},
        "providers": [
            {"name": "anthropic", "type": "anthropic", "api_key": "sk-up",
             "base_url": upstream.base_url},
            {"name": "ok", "type": "openai"}
        ],
        "models": [{"alias": alias, "routing": routing}],
        "virtual_keys": [{"key": KEY, "name": "test-key", "allowed_models": ["*"]}]
    }))
    .unwrap();
    crate::config::validate(&config).unwrap();

    let mut registry = crate::providers::build_registry(&config.providers[..1], &config.defaults)
        .await
        .unwrap();
    registry.insert(
        "ok".to_string(),
        Arc::new(OkProvider) as Arc<dyn ProviderAdapter>,
    );

    let router = crate::router::ModelRouter::from_config(&config, &registry).unwrap();
    let resolver = crate::classifier::RouteResolver::build(&config, router).unwrap();
    let (usage_writer, usage_rx) = UsageWriter::channel(16);
    let (event_dispatcher, events_rx) = EventDispatcher::channel(16);
    let state = AppState {
        config: Arc::new(config),
        providers: Arc::new(registry),
        resolver: Arc::new(resolver),
        rate_limit_backend: Arc::new(crate::ratelimit::MemoryBackend::new()),
        metrics: Arc::new(crate::metrics::Metrics::new()),
        ready: Arc::new(AtomicBool::new(true)),
        jwks_cache: Arc::new(crate::jwks::JwksCache::new(
            vec![],
            300,
            reqwest::Client::new(),
        )),
        usage_writer,
        budget_enforcer: Arc::new(crate::budget_enforcer::NoopBudgetEnforcer),
        event_dispatcher,
    };
    Harness {
        app: crate::server::build_router(state),
        usage_rx,
        events_rx,
    }
}

fn anthropic_only() -> Value {
    json!({"strategy": "round_robin",
           "targets": [{"provider": "anthropic", "model_id": MODEL_ID}]})
}

/// The Anthropic target first, the translate-only `ok` provider as fallback.
fn anthropic_then_ok() -> Value {
    json!({"strategy": "failover",
           "targets": [{"provider": "anthropic", "model_id": MODEL_ID}],
           "fallback": [{"provider": "ok", "model_id": "ok-v1"}]})
}

fn request(alias: &str, stream: bool) -> Value {
    json!({
        "model": alias,
        "max_tokens": 2048,
        "stream": stream,
        "thinking": {"type": "enabled", "budget_tokens": 1024},
        "messages": [{"role": "user", "content": "Weather in Oslo?"}]
    })
}

async fn post(app: &axum::Router, body: &Value) -> (StatusCode, String) {
    let req = Request::builder()
        .method("POST")
        .uri("/anthropic/v1/messages")
        .header("content-type", "application/json")
        .header("x-api-key", KEY)
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

/// `(event name, data)` pairs of an SSE body, skipping comments.
fn sse_events(body: &str) -> Vec<(String, Value)> {
    body.split("\n\n")
        .filter_map(|frame| {
            let mut event = None;
            let mut data = None;
            for line in frame.lines() {
                if let Some(e) = line.strip_prefix("event: ") {
                    event = Some(e.to_string());
                } else if let Some(d) = line.strip_prefix("data: ") {
                    data = Some(serde_json::from_str(d).unwrap());
                }
            }
            Some((event?, data?))
        })
        .collect()
}

fn owned(events: Vec<(&str, Value)>) -> Vec<(String, Value)> {
    events
        .into_iter()
        .map(|(n, d)| (n.to_string(), d))
        .collect()
}

// ── Non-streaming ────────────────────────────────────────────────────────────

#[tokio::test]
async fn non_stream_keeps_every_block_with_its_signature() {
    let alias = "anth-native-nonstream";
    let upstream = mock_upstream(Answer::ok(thinking_message(), &thinking_events())).await;
    let mut h = harness(alias, anthropic_only(), &upstream).await;

    let (status, body) = post(&h.app, &request(alias, false)).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let mut expected = thinking_message();
    expected["model"] = json!(MODEL_ID);
    assert_eq!(
        serde_json::from_str::<Value>(&body).unwrap(),
        expected,
        "the upstream message is passed through, only `model` set as before"
    );

    let usage = h.usage_rx.try_recv().expect("usage_log event");
    assert_eq!(
        (usage.model.as_str(), usage.provider.as_str()),
        (alias, "anthropic")
    );
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (20, 9));
    assert_eq!(usage.cache_read_tokens, 3);
    let event = h.events_rx.try_recv().expect("token_usage webhook");
    assert_eq!(event.total_tokens, 29);
}

#[tokio::test]
async fn non_stream_from_an_unsigned_compatible_upstream_is_unchanged() {
    let alias = "anth-native-unsigned";
    let upstream = mock_upstream(Answer::ok(unsigned_message(), &unsigned_events())).await;
    let mut h = harness(alias, anthropic_only(), &upstream).await;

    let (status, body) = post(&h.app, &request(alias, false)).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let mut expected = unsigned_message();
    expected["model"] = json!(MODEL_ID);
    assert_eq!(serde_json::from_str::<Value>(&body).unwrap(), expected);
    let usage = h.usage_rx.try_recv().expect("usage_log event");
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (47, 2));
}

// ── Streaming ────────────────────────────────────────────────────────────────

#[tokio::test]
async fn stream_keeps_signature_deltas_and_redacted_thinking() {
    let alias = "anth-native-stream";
    let upstream = mock_upstream(Answer::ok(thinking_message(), &thinking_events())).await;
    let mut h = harness(alias, anthropic_only(), &upstream).await;

    let (status, body) = post(&h.app, &request(alias, true)).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let mut expected = owned(thinking_events());
    // `model` on `message_start` is the requested alias, as before.
    expected[0].1["message"]["model"] = json!(alias);
    assert_eq!(sse_events(&body), expected, "events are forwarded verbatim");

    let usage = h.usage_rx.try_recv().expect("usage_log event");
    assert_eq!(
        (usage.model.as_str(), usage.provider.as_str()),
        (alias, "anthropic")
    );
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (20, 9));
    assert_eq!(usage.cache_read_tokens, 3);
    let event = h.events_rx.try_recv().expect("token_usage webhook");
    assert_eq!(event.total_tokens, 29);
}

#[tokio::test]
async fn stream_from_an_unsigned_compatible_upstream_is_unchanged() {
    let alias = "anth-native-stream-unsigned";
    let upstream = mock_upstream(Answer::ok(unsigned_message(), &unsigned_events())).await;
    let mut h = harness(alias, anthropic_only(), &upstream).await;

    let (status, body) = post(&h.app, &request(alias, true)).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let mut expected = owned(unsigned_events());
    expected[0].1["message"]["model"] = json!(alias);
    assert_eq!(sse_events(&body), expected);
    let usage = h.usage_rx.try_recv().expect("usage_log event");
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (47, 2));
}

#[tokio::test]
async fn stream_error_event_ends_the_stream_as_before() {
    let alias = "anth-native-stream-error";
    let mut events = thinking_events()[..4].to_vec();
    events.push((
        "error",
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "busy"}}),
    ));
    let upstream = mock_upstream(Answer::ok(thinking_message(), &events)).await;
    let h = harness(alias, anthropic_only(), &upstream).await;

    let (status, body) = post(&h.app, &request(alias, true)).await;

    assert_eq!(status, StatusCode::OK);
    let got = sse_events(&body);
    let (last_name, last) = got.last().unwrap();
    assert_eq!(last_name, "error");
    assert_eq!(last["type"], "error");
    assert_eq!(last["error"]["message"], "busy");
    assert_eq!(got.len(), 5, "no event follows the error: {got:?}");
    assert!(!got.iter().any(|(n, _)| n == "message_stop"));
}

#[tokio::test]
async fn stream_cut_before_message_stop_ends_in_an_error_event() {
    let alias = "anth-native-stream-cut";
    let events = thinking_events()[..6].to_vec();
    let upstream = mock_upstream(Answer::ok(thinking_message(), &events)).await;
    let h = harness(alias, anthropic_only(), &upstream).await;

    let (status, body) = post(&h.app, &request(alias, true)).await;

    assert_eq!(status, StatusCode::OK);
    let got = sse_events(&body);
    assert_eq!(got.len(), 7, "{got:?}");
    assert_eq!(got[6].0, "error");
    assert_eq!(got[6].1["type"], "error");
}

// ── Replay ───────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_thinking_tool_turn_is_replayed_to_the_upstream_unchanged() {
    let alias = "anth-native-replay";
    let upstream = mock_upstream(Answer::ok(thinking_message(), &thinking_events())).await;
    let h = harness(alias, anthropic_only(), &upstream).await;

    // Turn 1, then the client sends the assistant content back with the tool
    // result, as the SDKs do.
    let (status, first) = post(&h.app, &request(alias, false)).await;
    assert_eq!(status, StatusCode::OK, "{first}");
    let assistant = serde_json::from_str::<Value>(&first).unwrap()["content"].clone();
    let mut next = request(alias, false);
    next["messages"] = json!([
        {"role": "user", "content": "Weather in Oslo?"},
        {"role": "assistant", "content": assistant},
        {"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "toolu_1", "content": "4°C"}
        ]}
    ]);

    let (status, body) = post(&h.app, &next).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let seen = upstream.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 2);
    assert_eq!(
        seen[1]["messages"], next["messages"],
        "thinking blocks reach the upstream exactly as issued"
    );
    assert_eq!(
        seen[1]["messages"][1]["content"],
        thinking_message()["content"]
    );
}

// ── Failover to a non-Anthropic provider ─────────────────────────────────────

#[tokio::test]
async fn failover_to_a_non_anthropic_provider_is_translated() {
    let alias = "anth-native-failover";
    let upstream = mock_upstream(Answer::status(503)).await;
    let mut h = harness(alias, anthropic_then_ok(), &upstream).await;

    let (status, body) = post(&h.app, &request(alias, false)).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let resp: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(resp["type"], "message");
    assert_eq!(resp["model"], "ok-v1");
    assert_eq!(resp["content"], json!([{"type": "text", "text": "Hello"}]));
    assert_eq!(
        upstream.seen.lock().unwrap().len(),
        1,
        "anthropic was tried"
    );
    let usage = h.usage_rx.try_recv().expect("usage_log event");
    assert_eq!(usage.provider, "ok");
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (11, 7));
}

#[tokio::test]
async fn streaming_failover_to_a_non_anthropic_provider_is_translated() {
    let alias = "anth-native-failover-stream";
    let upstream = mock_upstream(Answer::status(503)).await;
    let mut h = harness(alias, anthropic_then_ok(), &upstream).await;

    let (status, body) = post(&h.app, &request(alias, true)).await;

    assert_eq!(status, StatusCode::OK, "{body}");
    let got = sse_events(&body);
    assert_eq!(got.first().unwrap().0, "message_start");
    assert_eq!(got[0].1["message"]["model"], alias);
    assert!(got.iter().any(|(_, d)| d["delta"]["text"] == "Hello"));
    assert_eq!(got.last().unwrap().0, "message_stop");
    let usage = h.usage_rx.try_recv().expect("usage_log event");
    assert_eq!(usage.provider, "ok");
    assert_eq!((usage.prompt_tokens, usage.completion_tokens), (11, 7));
}

// ── Other surfaces are unchanged ─────────────────────────────────────────────

#[tokio::test]
async fn chat_completions_on_the_same_provider_still_translate() {
    let alias = "anth-native-chat-surface";
    let upstream = mock_upstream(Answer::ok(thinking_message(), &thinking_events())).await;
    let h = harness(alias, anthropic_only(), &upstream).await;

    let req = Request::builder()
        .method("POST")
        .uri("/v1/chat/completions")
        .header("content-type", "application/json")
        .header("authorization", format!("Bearer {KEY}"))
        .body(Body::from(
            json!({"model": alias, "messages": [{"role": "user", "content": "Hi"}]}).to_string(),
        ))
        .unwrap();
    let resp = h.app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(resp.into_body(), usize::MAX)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["object"], "chat.completion");
    assert_eq!(body["choices"][0]["message"]["content"], "Let me check.");
    assert_eq!(
        body["choices"][0]["message"]["reasoning_content"],
        "First, the weather.Then the tool."
    );
}
