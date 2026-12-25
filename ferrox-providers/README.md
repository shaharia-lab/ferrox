# ferrox-providers

The provider translation layer from [Ferrox](https://github.com/shaharia-lab/ferrox),
as a standalone library.

Everything needed to speak OpenAI's chat-completions shape to **Anthropic**,
**OpenAI**, **Google Gemini**, **AWS Bedrock** and **Z.AI GLM** — the request and
response types, the Anthropic Messages translation, and the adapters — with none
of the gateway around them. No routing, load balancing, circuit breaking, rate
limiting, JWKS or auth.

Ferrox itself consumes this crate, so the translation is exercised by Ferrox's
compat suite (266 tests with `--all-features`) rather than maintained in two
places.

## Usage

```toml
[dependencies]
ferrox-providers = { git = "https://github.com/shaharia-lab/ferrox", tag = "providers-v0.6.0",
                     default-features = false, features = ["anthropic", "openai"] }
```

Pin to a tag rather than a branch: a merge on Ferrox's `main` should never
silently change your build. The crate is a workspace member inside the Ferrox
repo — Cargo resolves that automatically, no separate repository needed.

`providers-v0.1.0` is the first tagged reference point, cut once the crate's
public surface stopped moving (framework-free SSE frames in #148, framework-free
error bodies in #149). `providers-v0.2.0` follows with Bedrock `cachePoint`
support, Gemini implicit-cache token reporting, and image-part/ChatMessage
serialization fixes. `providers-v0.3.0` adds the Responses API wire types and
Responses↔ChatCompletion translation (including the streaming event state
machine), and Anthropic thinking-signature capture/replay with model-aware
`reasoning_effort`. `providers-v0.4.0` adds `ProxyError::ProviderStreamError` (an
OpenAI-format upstream's in-band `{"error":…}` stream frame, kept as received)
and `openai_stream_error_data`; matching `ProxyError` exhaustively needs the new
arm. Version 0.5.0 adds the [Anthropic pass-through](#anthropic-pass-through) and
Anthropic Workload Identity Federation:
`ProviderConfig::federation`, `ProxyError::CredentialUnavailable` and
`ProviderAdapter::credential_stats`; building `ProviderConfig` as a struct literal
or matching `ProxyError` exhaustively needs the new field or arm, and a federated
provider must be called from a Tokio runtime. Version 0.5.1 reports Bedrock
failures with the same `ProxyError` variants as the other adapters instead of
`AwsError` for all of them, turns the AWS SDK's own retries off, and keeps
request text out of Bedrock error messages (`providers-v0.5.1`). Version 0.6.0
passes on `Retry-After` and enforces the configured timeouts on every provider
(`providers-v0.6.0`): `ProxyError::RateLimited` and `ProxyError::BudgetExceeded`
are struct variants now, `ProviderError` has a `retry_after` field and
`RequestContext` a `metrics_name` field, so code that builds or matches them needs
a change. Each is a
plain git tag, **not** a GitHub Release, and is versioned independently of
Ferrox's own `v*` gateway releases.

The crate is not on crates.io yet, so a git dependency is the only way to consume
it. To track work that has landed on `main` but is not yet tagged, pin a commit
instead — never a branch:

```toml
ferrox-providers = { git = "https://github.com/shaharia-lab/ferrox", rev = "<commit-sha>", … }
```

```rust
use ferrox_providers::config::{DefaultsConfig, ProviderConfig, ProviderType};
use ferrox_providers::providers::build_registry;

let providers = vec![ProviderConfig {
    name: "anthropic".into(),
    provider_type: ProviderType::Anthropic,
    api_key: Some(std::env::var("ANTHROPIC_API_KEY")?),
    base_url: None,
    aws: None,
    timeouts: None,
    circuit_breaker: None,
}];

let registry = build_registry(&providers, &DefaultsConfig::default()).await?;
let adapter = &registry["anthropic"];
let response = adapter.chat(&request, "claude-sonnet-4-20250514").await?;
```

## Features

| Feature | Default | Effect |
| --- | :---: | --- |
| `anthropic` | ✅ | Anthropic Messages adapter |
| `openai` | ✅ | OpenAI adapter (also serves `ProviderType::Glm`) |
| `gemini` | ✅ | Google Gemini adapter |
| `bedrock` | — | AWS Bedrock adapter; pulls the AWS SDK |
| `axum` | — | `IntoResponse for ProxyError` and `SseFrame` → axum SSE `Event` |
| `openapi` | — | `utoipa::ToSchema` on the public response types |

The default build depends on **no web framework**: no `axum`, no `utoipa`, no
AWS SDK. That keeps a consumer off Ferrox's framework version treadmill and cuts
the dependency tree roughly in half (144 crates with `anthropic` alone, versus
266 with everything enabled).

### Streaming on an Anthropic-native surface

`openai_stream_to_anthropic_frames` drives the full Anthropic SSE protocol —
`message_start` → `content_block_start` → `ping` → N× `content_block_delta` →
`content_block_stop` → `message_delta` → `message_stop`, including `thinking`
blocks, `tool_use` with `input_json_delta`, and prompt-cache counters — and emits
a framework-free `ferrox_providers::sse::SseFrame` (just an `event` name and a
`data` payload). It needs **no** feature beyond a provider's.

Adapting frames to your own framework is the whole integration:

```rust
use ferrox_providers::anthropic_types::openai_stream_to_anthropic_frames;
use futures::StreamExt as _;

let events = openai_stream_to_anthropic_frames(model, msg_id, upstream)
    .map(|res| res.map(|f| my_framework::SseEvent::new(f.event, f.data)));
```

With the `axum` feature enabled you get that adapter for axum 0.7 for free, as
`openai_stream_to_anthropic_sse` (this is what the Ferrox binary serves). On any
other axum version, take the frames and write the two-line mapping above — do
not enable the feature, or you will compile a second axum into your tree.

### Anthropic pass-through

An adapter that speaks the Messages protocol itself (`AnthropicAdapter`)
reports `supports_native_anthropic()`, and `anthropic_messages` /
`anthropic_messages_stream` return the upstream's own answer
(`NativeAnthropicResponse`, or a stream of `NativeAnthropicEvent`) for a
request carrying `raw_anthropic_body`. Use them to serve an Anthropic-native
surface without the translation, which joins thinking blocks and drops their
signatures and `redacted_thinking`. Each item carries the usage the accounting
needs (`message_delta` on a stream) and a `terminal` flag on `message_stop`;
`with_model` / `with_message_model` set the reported model, and an upstream
`error` event or a stream cut before `message_stop` arrives as an `Err`
(`anthropic_error_frame` renders it).

### Error bodies

`ProxyError` maps onto either provider dialect, framework-free — each returns the
HTTP status alongside the JSON body, so you build the response yourself:

```rust
use ferrox_providers::error::{anthropic_error_body, openai_error_body, retry_after_secs};

let (status, body) = openai_error_body(&err);     // {"error":{"message","type","code"}} (+ "param" for InvalidRequest)
let (status, body) = anthropic_error_body(&err);  // {"type":"error","error":{"type","message"}}
let wait = retry_after_secs(&err);                // send as the Retry-After header, if any
```

Serve the shape that matches the surface the client called — SDKs parse these and
branch on `error.type`, so an OpenAI-shaped body on an Anthropic endpoint breaks
client retry logic. The `axum` feature's `IntoResponse for ProxyError` is a
convenience wrapper over `openai_error_body` that also sends `Retry-After`. Ferrox and any other gateway built
on this crate therefore emit identical error bytes, on both the response and the
mid-stream SSE `error` event.

Requesting a provider whose feature is disabled fails at `build_registry` time
with an actionable message, not at compile time — so a config file can name a
provider the binary was not built for and you get a clear error.

### OpenAI Responses API

`responses_types` holds the Responses wire types — the request, the `response`
object with its output items and usage, and the streaming events — plus
`to_chat_completion_request`, which translates a Responses create request into
the internal `ChatCompletionRequest` so every adapter above can serve it:

```rust
use ferrox_providers::responses_types::{to_chat_completion_request, ResponsesRequest};

let req: ResponsesRequest = serde_json::from_slice(&body)?;
let chat = to_chat_completion_request(&req)?; // Err → an OpenAI 400 naming `param`
```

`input` items map onto chat messages (`developer` → `system`, a run of
`function_call` items → one assistant message keyed by `call_id`,
`function_call_output` → a `tool` message), flat tools become nested ones, and a
`custom` tool becomes a function with a single string parameter `input`.
Responses-only knobs (`include`, `reasoning.summary`, `text.verbosity`,
`truncation`, the custom-tool names) ride on `_responses_*` keys in `extra`,
which no adapter forwards upstream. `reasoning.effort` becomes `reasoning_effort`,
which the Anthropic adapter maps to thinking per model:

- **Claude 4.6+:** adaptive thinking with `output_config.effort` (`xhigh` becomes
  `high` on 4.6; thinking summaries are requested on 4.7+).
- **Claude 3.7–4.5:** `thinking.type: "enabled"` with a budget below
  `max_tokens`. Room is added to `max_tokens` only when the client set none, or
  one too small for the 1024 minimum. A tool-call turn with no thinking block to
  replay gets no thinking, since manual mode requires one.
- **Older Claude, GLM, Kimi, unparsed ids, `none`:** no thinking config is
  sent (models that think by default, like Claude Opus 5, still do).
- **While thinking:** `temperature` and a `top_p` below 0.95 (any `top_p` on
  4.7+) are dropped, and a forced `tool_choice` becomes `auto`.
- **Sampling, thinking or not (Anthropic and Bedrock):** Claude 4.7+ gets no
  `temperature` or `top_p`. Older Claude gets only one: `temperature`, or
  `top_p` when `temperature` is the default 1. Anthropic rejects these with a
  400. A request with a `raw_anthropic_body` is passed through unchanged.
- An explicit `_anthropic_thinking` wins. A `reasoning` item whose
  `encrypted_content` Ferrox encoded is replayed as a signed `thinking` block at
  the start of the assistant turn it preceded.

The translation is **stateless**: `previous_response_id`, `conversation`,
stored `prompt` templates, `background: true`, OpenAI-hosted built-in tools (`web_search`, `file_search`,
`code_interpreter`, `computer`, `mcp`, …) and `input_file` content are rejected
as `ProxyError::InvalidRequest` — an `invalid_request_error` 400 whose `param`
names the offending field — rather than silently dropped. `store` is accepted
and ignored.

`responses_emitter` goes the other way. `to_responses_response` encodes a chat
completion as a `response` object (a `reasoning` item, a `message` item, then one
`function_call` / `custom_tool_call` per tool call; `finish_reason: length` →
`incomplete` with `max_output_tokens`; the request echoed back, `store: false`).
`ResponsesEmitter` is the streaming state machine — framework-free, emitting
`SseFrame`s like the Anthropic emitter:

```rust
use ferrox_providers::responses_emitter::{new_response_id, responses_stream_to_frames, ResponsesEmitter};

let frames = responses_stream_to_frames(ResponsesEmitter::new(&req, new_response_id()), upstream);
```

It produces `response.created` → `response.in_progress` → per item
`output_item.added` … `output_item.done` → exactly one of `response.completed`,
`response.incomplete` or `response.failed` (which carries the full `response`
and its `usage`), each with a monotonic `sequence_number` and **no** `[DONE]`.
Chat `reasoning_content` streams as `reasoning_text` events. An upstream error
before any event becomes a bare `error` event. With the `axum` feature,
`responses_stream_to_sse` is the axum adapter. An adapter that puts an Anthropic
thinking signature on `_anthropic_thinking_signature` (message / chunk-choice
`extra`) gets it back as the reasoning item's `encrypted_content`. The Anthropic
adapter sets it from each streamed `signature_delta`, and from a non-streaming
response with exactly one signed thinking block. Several blocks are joined into
one reasoning text that no single signature verifies, so they carry none.
Serving Chat Completions from this crate? `strip_thinking_signature` /
`strip_thinking_signature_chunk` remove that private key first.

**Native passthrough.** A provider configured with `responses: native`
(`ResponsesMode::Native`; the OpenAI adapter only) reports
`supports_native_responses()`, and its `responses` / `responses_stream` take the
client's body as a JSON object, POST it to `{base_url}/responses` with only
`model` replaced, and return the upstream's answer untouched: a
`NativeResponse` (the body bytes) or a stream of `NativeResponsesEvent`s (the
SSE `event` / `data`). Each carries its `usage` in the internal shape, read only
from the body or the terminal event. Every other adapter keeps the trait
defaults: `false`, and an error. `reject_native_stateful_features` is the
stateless check for that path (the translation's, plus `store: true`).

## MSRV

**1.88**, upheld for every feature combination *except* `bedrock`: the AWS SDK
crates declare `rust-version = 1.94.1` of their own, so enabling `bedrock` raises
the effective floor to theirs. This is the main reason `bedrock` is opt-in.

## Known rough edges

Carried over from the extraction and worth knowing before depending on the API:

- **`ProxyError` still carries gateway-flavoured variants** (`RateLimited`,
  `BudgetExceeded`, `CircuitOpen`) that this crate never constructs. Splitting
  the enum would ripple through every Ferrox handler, so it was left alone.
- **`DefaultsConfig` carries `retry` / `circuit_breaker`**, which the adapters
  never read. They are part of the same deserialized YAML object; dropping them
  would silently discard that gateway policy on round-trip. (`ProviderConfig`
  no longer carries a dead `retry` — removed in #145.)
- **`parse_sse_stream` takes a `reqwest::Response`**, so `reqwest`'s major
  version is part of the public API surface.

These would be worth resolving before any crates.io publish.

## License

MIT, same as Ferrox.
