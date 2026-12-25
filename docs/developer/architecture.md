# Architecture

## Overview

Ferrox is a stateless HTTP proxy. Every request is self-contained; no session state is shared between instances. This makes it trivially horizontally scalable.

```mermaid
flowchart TD
    OAI[OpenAI SDK]  -->|POST /v1/chat/completions\nAuthorization: Bearer| Axum
    RSP[OpenAI SDK Responses / Codex CLI]  -->|POST /v1/responses\nAuthorization: Bearer| Axum
    ANT[Anthropic SDK / Claude Code CLI] -->|POST /anthropic/v1/messages\nx-api-key| Axum

    subgraph Ferrox["Ferrox (single binary)"]
        Axum[axum HTTP server]
        Auth[auth middleware\nBearer token or x-api-key — static key or JWT]
        Translate[format translation\nAnthropic ↔ internal OpenAI format]
        Resolver[RouteResolver\nstatic alias, or classifier -> served alias]
        Router[ModelRouter\nalias -> RoutePool]
        Dispatch[dispatch\nprimary targets + fallback chain]
        CB[CircuitBreaker\nper provider+model]
        Retry[execute_with_retry\nexponential backoff + jitter]

        Axum --> Auth
        Auth --> Translate
        Translate --> Resolver
        Resolver --> Router
        Router --> Dispatch
        Dispatch --> CB
        CB --> Retry
    end

    Retry -->|HTTP| Anthropic
    Retry -->|HTTP| OpenAI
    Retry -->|HTTP| Gemini
    Retry -->|AWS SDK| Bedrock

    Resolver -.->|classified alias only\nHTTP, capped request text| Jev[Classifier\nTypeSafe Jev]

    Ferrox -->|Prometheus text| Scraper[Prometheus scraper]
    Ferrox -->|OTLP gRPC| Collector[OTEL Collector]
```

## Repository layout

This is a Cargo workspace with five crates:

- **`ferrox/`** — the gateway binary (this document describes its internals)
- **`ferrox-cp/`** — the control plane binary (Phase 3, in progress)
- **`ferrox-budget/`** — when a token budget's periods start and end, shared by
  the gateway and the control plane
- **`ferrox-jwks/`** — fetches and caches the public keys of JWT issuers, shared
  by the gateway and the control plane
- **`ferrox-providers/`** — the provider translation layer, as a reusable library

`ferrox-providers` holds everything needed to translate between the OpenAI wire
format and each provider's API — the wire types, `ProxyError`, the Anthropic
Messages translation, and the adapters themselves — and nothing about the
gateway. It is a separate crate so other applications can embed the translation
without the routing, load balancing, circuit breaking, rate limiting and auth
that surround it here. `ferrox` depends on it with every feature enabled and
aliases its modules into the crate root, so gateway code still writes
`crate::types::…` and `crate::providers::…` as before.

Its default build pulls in no web framework and no AWS SDK; `axum`, `openapi`
and `bedrock` are opt-in features. See `ferrox-providers/README.md` for the
feature matrix and MSRV.

## Control plane (`ferrox-cp`)

The control plane manages JWT signing keys, API clients, and token issuance. It is a separate binary in the workspace (`ferrox-cp/`) that connects to a PostgreSQL database.

The single binary exposes four concerns on the same port (`CP_PORT`, default `9090`):

| Path prefix | Auth | Description |
|---|---|---|
| `/.well-known/`, `/token`, `/healthz` | none / client key / partner token | Public API |
| `/api/*` | `CP_ADMIN_KEY` Bearer | Admin REST API |
| `/` (everything else) | — | Embedded React SPA |

### Admin UI

A React + TypeScript SPA is embedded in the binary at compile time via `include_dir!`.
Axum serves it through a `.fallback(serve_spa)` handler — API routes always take
priority.  The SPA communicates exclusively with the admin REST API using the
`CP_ADMIN_KEY`, which the login screen validates and stores in `sessionStorage`. It
survives a reload, but not closing the tab, and each new tab asks for it.

```
GET /  →  serve_spa  →  index.html  →  React Router handles client-side navigation
GET /assets/*.js  →  serve_spa  →  embedded JS bundle (MIME: application/javascript)
```

The UI is built with `npm run build` in `ferrox-cp/ui/` and outputs to `ferrox-cp/ui/dist/`.
Docker builds this in a dedicated `node:22-slim` stage before the Rust builder.  A
committed placeholder `dist/index.html` keeps `cargo build` working without a prior
npm build.

### Public API

Three HTTP endpoints served by an axum router on `CP_PORT` (default `9090`):

| Endpoint | Auth | Description |
|---|---|---|
| `GET /.well-known/jwks.json` | None | Active public keys in JWKS format; `Cache-Control: max-age=300` |
| `POST /token` | Bearer `sk-cp-<key>`, or a partner's JWT in the form | Exchange an API key or a partner's token for a signed JWT |
| `GET /healthz` | None | DB connectivity probe; `503` if unreachable |

**Token issuance flow (`POST /token` with a client API key):**

1. Extract `sk-cp-<key>` from `Authorization: Bearer`
2. Look up client by 8-char key prefix (fast indexed lookup)
3. `bcrypt::verify` the full key against stored hash (run on blocking thread)
4. Check `client.active = true`
5. Decrypt active signing key (AES-256-GCM), build `JwtSigner`, sign JWT
6. Write `token_issued` audit log entry (non-fatal if this fails)
7. Return `{access_token, token_type, expires_in}`

**Token exchange flow (`POST /token` with the token exchange `grant_type`, RFC 8693):**

1. Read the form (at most 64 KB) and check its parameters
2. Read `iss` from the partner's token, not verified yet, and find the enabled partner in `federated_issuers`
3. Get the key from the shared key cache (`ferrox-jwks`), which fetches the partner's keys if needed
4. Verify the signature, `iss`, `aud`, `exp` and `nbf`, then compare `sub` with `allowed_subjects`
5. Check that the linked client is active
6. Sign a JWT for the client as above, with the partner's `iss` and `sub` in the `act` claim. It never outlives the partner's token
7. Write a `token_issued` audit entry with the partner's issuer and subject. If this fails, no token is returned

The caller gets one general error for every refused token. The reason is only in the log.

### Crypto core

The crypto layer (`ferrox-cp/src/crypto/`) provides three capabilities:

| Module | Responsibility |
|---|---|
| `keys` | Generate RSA-2048 keypairs; exports private key as PKCS#1 DER, public key as SubjectPublicKeyInfo DER |
| `encrypt` | AES-256-GCM encrypt/decrypt; stored blob format is `[12-byte nonce][ciphertext+tag]` |
| `jwks` | Convert a DER public key to a JWK object (RFC 7517) for the JWKS endpoint |
| `jwt` | `JwtSigner` — signs JWTs for clients; claims include `ferrox.allowed_models`, `ferrox.rate_limit`, `ferrox.client_id`, `ferrox.token_budget`, `ferrox.budget_period`, and `act` for an exchanged token |

**Private key storage pipeline:**

```
generate_keypair()          → PKCS#1 DER (plaintext)
  ↓ encrypt_private_key()   → [nonce][ciphertext]  stored in signing_keys.private_key (BYTEA)
  ↓ decrypt_private_key()   → PKCS#1 DER (plaintext)
  ↓ EncodingKey::from_rsa_der  → signs JWT
```

**Startup key seeding:** if `signing_keys` is empty at startup, one RSA-2048 keypair is generated and persisted automatically. Subsequent restarts detect the existing key and skip generation (idempotent).

### Data layer

Five tables form the persistence model:

| Table | Purpose |
|---|---|
| `clients` | API client registrations — name, bcrypt-hashed key, allowed models, rate-limit settings, token budget |
| `signing_keys` | RS256 keypairs — private key is AES-256-GCM encrypted at rest; public key is DER-encoded SubjectPublicKeyInfo |
| `audit_log` | Append-only event log — `client_created`, `token_issued`, `key_rotated`, `client_revoked`, `client_reactivated`, `budget_exceeded`, `federated_issuer_created`, `federated_issuer_updated`, `federated_issuer_deleted` |
| `federated_issuers` | Partners registered for exchanging their own tokens — issuer, key URL, audience, algorithms, allowed subjects, and the client whose limits apply |
| `usage_log` | Per-request token usage records written by the gateway — client, model, provider, prompt/completion tokens, latency |

Migrations are embedded in the binary at compile time via `sqlx::migrate!("./migrations")` and applied at startup. The `MIGRATOR` static is `pub` so integration tests can reference it with `#[sqlx::test(migrator = "crate::MIGRATOR")]`.

### Repository pattern

Each table has a typed repository struct (`ClientRepository`, `SigningKeyRepository`, `AuditRepository`, `FederatedIssuerRepository`). All SQL is written with runtime queries (`sqlx::query_as::<_, T>(sql).bind(...)`) rather than compile-time macros so the binary compiles without a live database. Repositories borrow a `&PgPool` and are cheap to construct per request.

```
ferrox-cp/src/
  main.rs             startup, MIGRATOR static, axum router wiring, background tasks
  budget.rs           periodic budget checker (every 60s: revokes over-budget clients, brings back those within budget)
  config.rs           CpConfig loaded from env vars
  state.rs            CpState (db pool + config, Arc-wrapped)
  ui.rs               SPA handler: include_dir! embedding + MIME-typed serving

  handlers/
    health.rs         GET /healthz
    jwks.rs           GET /.well-known/jwks.json
    token.rs          POST /token; issues tokens for both ways
    token_exchange.rs checks the token of a partner (RFC 8693)
    admin/
      clients.rs      CRUD + revoke + usage + budget + reactivate
      signing_keys.rs list + rotate
      audit.rs        filterable list
      federated_issuers.rs  CRUD for partner issuers

  middleware/
    admin_auth.rs     Bearer token check (subtle::ConstantTimeEq)

  db/
    mod.rs            re-exports all repo types
    models.rs         Client, SigningKey, AuditEntry, AuditEvent, FederatedIssuer, UsageRecord, UsageSummary
    error.rs          RepoError (Conflict / NotFound / UnknownClient / Database)
    client_repo.rs    CRUD + revoke + paginate + budget + reactivate + find_over_budget
    signing_key_repo.rs  create / get_active / retire for signing keys
    audit_repo.rs     record / list / count_tokens_issued
    federated_issuer_repo.rs  CRUD, each change in one transaction with its audit entry
    usage_repo.rs     batch insert + summarize + paginated list for usage records

ferrox-cp/migrations/
  20240001000000_initial_schema.sql
  20240002000000_usage_log.sql
  20240003000000_client_budgets.sql
  20240004000000_usage_log_cache_tokens.sql
  20240005000000_usage_log_classifier.sql
  20240006000000_budget_anchor.sql
  20240007000000_budget_revoked.sql
  20240008000000_federated_issuers.sql

ferrox-cp/ui/       React SPA (Vite + TypeScript + Tailwind)
  src/
    pages/          Dashboard, Clients, ClientDetail, SigningKeys, AuditLog, Login
    components/     Layout sidebar, minimal Tailwind UI kit
    api.ts          typed fetch wrapper, sessionStorage key storage
  dist/
    index.html      placeholder (real build output is git-ignored)
```

### Environment variables

| Variable | Required | Default | Description |
|---|---|---|---|
| `DATABASE_URL` | yes | — | PostgreSQL connection string |
| `CP_ENCRYPTION_KEY` | yes | — | 64 hex chars (32 bytes) — AES-256-GCM key for private keys at rest |
| `CP_ADMIN_KEY` | yes | — | Static bearer token protecting all admin endpoints |
| `CP_ISSUER` | no | `https://ferrox-cp` | `iss` claim in signed JWTs |
| `CP_PORT` | no | `9090` | TCP port for the control-plane HTTP server |

---

## Gateway module map

```
ferrox/src/
  main.rs             startup, graceful shutdown
  server.rs           axum router, middleware stack
  config.rs           YAML loading, env var interpolation, validation
  state.rs            AppState (shared, Arc-wrapped)
  auth.rs             Bearer token auth: static virtual key or JWKS-validated JWT + budget reservation
  issuer_policy.rs    limits for tokens of issuers whose claims are not trusted
  budget_enforcer.rs  BudgetEnforcer trait, RedisBudgetEnforcer (Lua scripts), NoopBudgetEnforcer
  event_dispatcher.rs async webhook dispatcher: mpsc channel → per-endpoint delivery with retry + semaphore
  usage_writer.rs     async batched writer: mpsc channel → background flush to usage_log table
  router.rs           ModelRouter: alias -> Arc<RoutePool>
  openapi.rs          utoipa ApiDoc: OpenAPI 3.x spec served at /api-schema + /openapi.json
  retry.rs            execute_with_retry, is_retryable, backoff_duration
  metrics.rs          thin shim: initialises telemetry::metrics at startup

  classifier/
    mod.rs            Classifier trait, Tier, Classification, ClassifierError
    cache.rs          DecisionCache: per-classifier bounded TTL cache of followed answers, keyed by a SHA-256 digest
    input.rs          ClassifierInput: capped user/assistant text from a chat or Responses request
    jev.rs            JevClassifier: one choice question per request to TypeSafe's /v1/systemone
    resolver.rs       RouteResolver: requested alias -> RouteDecision (served pool + classification record); per-classifier circuit breaker

  lb/
    mod.rs            RoutePool, RouteTarget, select_target
    strategy.rs       LbStrategy: RoundRobin, Weighted, Failover, Random
    circuit_breaker.rs  lock-free CircuitBreaker (AtomicU8 state, AtomicU32 counters)

  ratelimit/
    mod.rs            re-exports: RateLimitBackend trait, MemoryBackend, RedisBackend
    backend.rs        RateLimitBackend async trait
    memory.rs         MemoryBackend: lock-free per-instance token buckets (default)
    redis_backend.rs  RedisBackend: token bucket Lua script via deadpool-redis
    token_bucket.rs   lock-free TokenBucket (GCRA: one AtomicU64, CAS loop)

  telemetry/
    mod.rs            init_logging (tracing-subscriber stack)
    metrics.rs        Prometheus Lazy<CounterVec/HistogramVec/GaugeVec> statics
    otel.rs           OTLP tracer initialisation and shutdown

  handlers/
    mod.rs
    chat.rs           chat_completions handler; dispatch (generic retry/failover loop) + dispatch_non_stream, dispatch_stream
    anthropic_messages.rs  /anthropic/v1/messages handler (Anthropic wire encoding only)
    responses.rs      /v1/responses handler (per-target native passthrough or translation)
    finalize.rs       shared per-request accounting: RequestFinalizer, FinalizedStream, error metrics
    health.rs         /healthz, /readyz
    models.rs         /v1/models

ferrox-providers/src/
  lib.rs              crate root; feature matrix documented here
  config.rs           the adapter-facing config subtree (ProviderConfig, DefaultsConfig, …)
  error.rs            ProxyError enum; OpenAI-format HTTP responses behind `axum`
  types.rs            OpenAI wire types (request, response, chunk)
  anthropic_types.rs  Anthropic Messages translation; SSE emitters behind `axum`

  providers/
    mod.rs            ProviderAdapter trait, ProviderRegistry, parse_sse_stream
    anthropic.rs      Anthropic Messages API adapter          [feature: anthropic]
    anthropic_events.rs  Anthropic streaming event processor
    anthropic_federation.rs  Workload Identity Federation token exchange and renewal
    openai.rs         OpenAI Chat Completions adapter         [feature: openai]
    gemini.rs         Gemini generateContent adapter          [feature: gemini]
    bedrock.rs        AWS Bedrock Converse adapter            [feature: bedrock]
```

The gateway serves its own OpenAPI 3.x document (built at compile time by
`utoipa` from `#[utoipa::path]` handler annotations and `ToSchema` types) from a
cold, unauthenticated `GET /api-schema` (alias `GET /openapi.json`) — the only
API-discovery surface for gateway-only deployments. The committed
`ferrox/openapi.json` snapshot is drift-guarded by a test. The control plane
does the same for its REST API: `ferrox-cp/src/openapi.rs` serves a fully
modeled document at `GET /api-schema` (alias `GET /openapi.json`), with the
committed `ferrox-cp/openapi.json` snapshot drift-guarded the same way.

---

## Request lifecycle

```mermaid
sequenceDiagram
    participant C as Client
    participant A as Auth Middleware
    participant JWKS as JwksCache
    participant RR as RouteResolver
    participant K as Classifier
    participant R as ModelRouter
    participant P as RoutePool
    participant CB as CircuitBreaker
    participant Up as Upstream Provider

    C->>A: POST /v1/chat/completions<br/>Authorization: Bearer <token>

    alt token looks like a JWT (two dots)
        A->>A: peek issuer (base64 decode payload, no sig check)
        A->>JWKS: get_decoding_key(issuer, kid)
        JWKS-->>A: DecodingKey + Algorithm
        A->>A: full JWT validation (signature, exp, nbf, aud)
        A->>A: limits from the ferrox claims, lowered to the issuer's policy if it has one
        A->>A: check the subject's rate limit (RateLimitBackend)
    else static virtual key
        A->>A: lookup key in virtual_keys config
        A->>A: check per-key rate limit (RateLimitBackend)
    end

    A->>RR: attach RequestContext, forward request

    alt classified alias
        RR->>RR: if x-ferrox-classifier is skip, serve fallback_alias (opt_out)
        RR->>RR: decision cache lookup (digest of alias, tiers and input), a hit skips the call
        RR->>RR: if the classifier's breaker is open, serve fallback_alias (breaker_open)
        RR->>K: classify capped user/assistant text, one attempt within timeout_ms
        K-->>RR: tier and confidence, or timeout / error
        RR->>RR: decide on the tier's alias or fallback_alias<br/>(low confidence, unknown tier, shadow, failure)
    else statically routed alias
        RR->>RR: served alias = requested alias
    end

    RR->>R: served alias
    R->>P: resolve model alias

    loop primary targets (LB strategy)
        P->>CB: can_serve()? (read-only)
        CB-->>P: true / false
    end

    P->>CB: try_acquire() on the selected target
    CB->>Up: send request (with retry)

    alt success
        Up-->>C: response / SSE stream
    else all targets fail
        P->>P: try fallback chain
        P-->>C: 502, or the primary's error if no fallback was tried
    end
```

After dispatch, every inbound handler hands accounting to
`handlers/finalize.rs`: `RequestFinalizer::finish` closes a non-streaming
request, `RequestFinalizer::wrap_stream` closes a streaming one, and
`record_error_metrics` covers a failed dispatch. Closing a request records the
request/latency/token metrics, the `usage_log` row, the `token_usage` webhook
and the budget reconciliation — in one place, so each handler keeps only its
own wire encoding.

The budget reservation that `auth_middleware` takes for a budgeted inference
request travels as its own request extension, a `BudgetReservation` guard
(`budget_enforcer.rs`). The finalizer claims it with one atomic swap and
reconciles it against actual usage. Every other exit drops the last clone
unclaimed, and that drop spawns a full refund. Those exits are an error
return, an extractor rejection, a dispatch failure, and a handler future
cancelled by a client disconnect. Requests without a budget never allocate one.

---

## Concurrency model

The hot path (routing, circuit breaking, memory rate limiting) is entirely lock-free. The `RwLock` for the JWKS cache is taken only on TTL refresh — rare after warmup.

| Component | Primitive | Notes |
|---|---|---|
| Circuit breaker state | `AtomicU8` | CAS transitions between Closed/Open/HalfOpen |
| Circuit breaker probe guard | `AtomicBool` | CAS allows exactly one probe at a time |
| Failure/success counters | `AtomicU32` | Incremented with `fetch_add` |
| Token bucket (memory backend) | `AtomicU64` | CAS loop moves the time the bucket is full again |
| Round-robin counter | `AtomicUsize` | Monotonically incrementing, modulo target count |
| Weighted slot counter | `AtomicUsize` | Monotonically incrementing, modulo slot array length |
| JWKS key cache | `tokio::sync::RwLock` | Write held briefly on TTL refresh (background task) |
| MemoryBackend bucket map | `std::sync::RwLock` | Write held only when a new key is first seen |
| Redis backend | `deadpool-redis` async pool | One Lua round-trip per rated request |

The `AppState` struct is wrapped in `Arc` and cloned into each request handler. The rate limit backend (`Arc<dyn RateLimitBackend>`) is chosen at startup — memory or Redis — and is transparent to the rest of the gateway.

---

## Weighted load balancing

Weights are pre-expanded into a slot array at config load time. Example: weights `[70, 30]` are GCD-reduced to `[7, 3]`, then expanded to 10 slots: `[0,0,0,0,0,0,0,1,1,1]`. The hot path is a single atomic increment and a modulo lookup; no runtime division.

```mermaid
flowchart LR
    Weights["weights: [70, 30]"]
    GCD["GCD reduce: [7, 3]"]
    Slots["expand: [0,0,0,0,0,0,0,1,1,1]"]
    Counter["AtomicUsize counter"]
    Pick["counter % slots.len()"]

    Weights --> GCD --> Slots
    Counter --> Pick
    Slots --> Pick
    Pick --> Target["target index"]
```

---

## Streaming

SSE responses are passed through `FinalizedStream` (`handlers/finalize.rs`), which records token metrics from each chunk carrying `usage` and finalizes the request exactly once. When the upstream ends it records latency, request metrics, usage, the webhook and the budget reconciliation before it reports its own end, so the handler's chained terminal frame (`[DONE]`, or the Anthropic `message_stop`) always follows the accounting. An upstream error part-way ends the stream there: `FinalizedStream` logs it once at `WARN` (request id, alias, provider, model id, upstream status, chunks already forwarded), counts it in `ferrox_errors_total`, passes the error on and then ends as above, and each handler turns that error into its surface's terminal error event (an OpenAI `{"error":{…}}` frame then `[DONE]`; Anthropic `event: error`; Responses `response.failed` or `error`) instead of letting axum abort the body. An in-band upstream error frame (`data: {"error":{…}}` after a 200) is surfaced by the OpenAI adapter as `ProxyError::ProviderStreamError`, which keeps the frame so the chat surface forwards it unchanged. If the stream is dropped first — client disconnect — the same accounting runs from `Drop`, with the budget reconciliation spawned onto the runtime. The once-guard is an owned `Option`; nothing on this path takes a lock or allocates per chunk.

```mermaid
sequenceDiagram
    participant Up as Upstream
    participant F as Ferrox
    participant C as Client

    Up->>F: SSE chunk stream
    loop each chunk
        F->>F: parse chunk
        F->>F: record token usage (if usage present)
        F->>C: forward chunk as SSE event
    end
    F->>F: record latency + request metrics
    F->>C: data: [DONE]
```

---

## Circuit breaker state transitions

```mermaid
stateDiagram-v2
    [*] --> Closed : startup

    Closed --> Open : failure_count >= threshold\n(CAS Closed->Open)
    Open --> HalfOpen : recovery_timeout elapsed\n(CAS Open->HalfOpen)
    HalfOpen --> Closed : success_count >= threshold\n(CAS HalfOpen->Closed)
    HalfOpen --> Open : probe fails\n(CAS HalfOpen->Open)

    note right of HalfOpen
        Only one probe allowed at a time.
        AtomicBool CAS guards the probe slot.
    end note
```

Selection never claims the probe slot. `RoutePool::select_target` filters the primaries with the read-only `CircuitBreaker::can_serve()`, and calls `try_acquire()` only on the target the strategy picked, so a half-open primary that is not chosen stays available to the next request. If another request claims the pick's slot in between, the strategy picks again among the remaining targets. Fallbacks are acquired one at a time, just before each is attempted.

`try_acquire()` returns a `ProbePermit` that the dispatcher settles with the attempt's outcome (`success()` / `failure()`). A permit dropped unsettled releases the slot and leaves the state and counters untouched. That covers an error that says nothing about the target's health (for example an upstream 400) and a request cancelled mid-attempt (client disconnect), so no exit leaves a half-open target out of rotation.

---

## Error handling

All errors are represented by the `ProxyError` enum. It implements `axum::response::IntoResponse`, which maps each variant to the appropriate HTTP status and an OpenAI-compatible JSON body.

Retryable errors (5xx, 429, timeouts, failed connections) go through the retry + fallback pipeline before producing a final error response. An upstream 403 and `CredentialUnavailable` are not retried but still go to the fallbacks. Other errors, such as an upstream 401 or 404, are returned immediately. `is_retryable` and `should_failover` in `ferrox/src/retry.rs` decide.
