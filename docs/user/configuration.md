# Configuration Reference

Ferrox is configured via a single YAML file. The config path is resolved in this order:

1. `LLM_PROXY_CONFIG` environment variable
2. `./config/config.yaml`
3. `/etc/ferrox/config.yaml`

Environment variables can be embedded anywhere in string values using `${VAR}` or `${VAR:-default}` syntax. Substitution is done on the already-parsed YAML value tree, so injected values with special characters are always safe.

## Top-level structure

```yaml
server:               { ... }   # optional; all fields have defaults
telemetry:            { ... }   # optional; all fields have defaults
defaults:             { ... }   # optional; all fields have defaults
providers:            [ ... ]   # required
classifiers:          [ ... ]   # optional; classifiers for classified model aliases
models:               [ ... ]   # required
virtual_keys:         [ ... ]   # optional; static Bearer keys
trusted_issuers:      [ ... ]   # optional; JWKS-based JWT auth
jwks_cache_ttl_secs:  300       # optional; default 300
rate_limiting:        { ... }   # optional; default: memory backend
usage_database_url:   "..."     # optional; PostgreSQL URL for usage tracking
event_endpoints:      [ ... ]   # optional; webhook push notifications
```

`virtual_keys` and `trusted_issuers` are both optional. You can use one, the other, or both simultaneously.

---

## server

```yaml
server:
  host: "0.0.0.0"          # bind address
  port: 8080                # bind port
  graceful_shutdown_timeout_secs: 30
  max_request_body_bytes: "${FERROX_MAX_REQUEST_BODY_BYTES:-33554432}"   # 32 MiB default; env-overridable

  timeouts:
    connect_secs: 10   # TCP + TLS handshake to provider
    ttfb_secs: 60
    idle_secs: 300
```

All fields have defaults and are optional. Of `server.timeouts`, only `ttfb_secs` is used: a request may take `ttfb_secs` plus one hour in total. The timeouts for calls to providers are set in [`defaults`](#defaults) or on the provider.

---

## telemetry

```yaml
telemetry:
  log_level: "info"    # trace | debug | info | warn | error
  log_format: "json"   # json | text

  metrics:
    enabled: true
    path: "/metrics"

  tracing:
    enabled: false
    otlp_endpoint: "http://otel-collector:4317"
    service_name: "ferrox"
    service_version: "0.1.0"
    sample_rate: 1.0   # 0.0 = off, 1.0 = 100%
```

---

## defaults

Applied to every provider unless the provider block overrides them.

```yaml
defaults:
  timeouts:
    connect_secs: 10      # TCP + TLS handshake to the provider
    ttfb_secs: 60         # until a streaming response starts
    idle_secs: 300        # longest silence in a stream that has started

  retry:
    max_attempts: 3
    initial_backoff_ms: 100
    max_backoff_ms: 2000
    jitter: true          # adds random jitter up to initial_backoff_ms

  circuit_breaker:
    failure_threshold: 5    # failures before opening
    success_threshold: 2    # successful probes needed to close
    recovery_timeout_secs: 30
```

**Timeouts** work the same for every provider type:

- **`ttfb_secs`** limits how long a *streaming* request waits for the response to start. When it is exceeded, the request is retried and fails over. It applies to each attempt: with `max_attempts: 3` and 60 seconds, failover to another provider can take 3 minutes. `0` turns the limit off.
- **`idle_secs`** limits how long a stream that has started may stay silent. Anything the provider sends counts as activity, including keep-alive comments and `ping` events. When it is exceeded, the stream ends with an `upstream_timeout` error; it cannot fail over, because the response has already started. An error response that stalls is cut off after the same time. `0` turns the limit off.
- A **non-streaming** request has neither limit, since the provider answers only once the whole response has been generated. It may take `ttfb_secs` plus one hour in total.

**Upgrading from 0.11.1 or earlier:** those versions accepted `ttfb_secs` and `idle_secs` but did not enforce them.

- A streaming model that takes longer than `ttfb_secs` (60 by default) to start used to work and now times out. Raise `ttfb_secs` for such a provider.
- If your configuration sets `idle_secs: 30`, which used to be the default, consider raising it: a reasoning model can be silent for longer than that.

---

## providers

A list of upstream provider connections. You can have multiple entries of the same type to use multiple API keys or base URLs.

```yaml
providers:
  - name: anthropic-primary        # unique name, referenced by models
    type: anthropic                # anthropic | openai | gemini | bedrock
    api_key: "${ANTHROPIC_API_KEY}"
    base_url: "https://api.anthropic.com"   # optional override

    # Optional per-provider overrides:
    timeouts:
      ttfb_secs: 90
    circuit_breaker:
      failure_threshold: 3
```

An Anthropic provider can use [Workload Identity Federation](providers.md#workload-identity-federation) instead of an `api_key`:

```yaml
  - name: anthropic-federated
    type: anthropic
    federation:
      identity_token_file: /var/run/secrets/anthropic.com/token
      federation_rule_id: "${ANTHROPIC_FEDERATION_RULE_ID}"
      organization_id: "${ANTHROPIC_ORGANIZATION_ID}"
```

For Bedrock, omit `api_key` and configure the `aws` block. With no `aws.auth`,
credentials come from the AWS default chain (environment variables, `~/.aws` /
SSO, instance roles, IRSA). See [providers.md](providers.md#aws-bedrock) for the
static-keys / profile / AssumeRole auth modes.

```yaml
  - name: bedrock-us
    type: bedrock
    aws:
      region: "${AWS_REGION:-us-east-1}"
```

| Field | Required | Description |
|---|---|---|
| `name` | yes | Unique identifier used in model routing |
| `type` | yes | Provider type: `anthropic`, `openai`, `gemini`, `bedrock`, `glm` |
| `api_key` | yes* | API key (*not required for Bedrock, or for Anthropic with `federation`) |
| `base_url` | no | Override the default endpoint. Must include the API version prefix (e.g. `https://api.openai.com/v1`). The adapter appends only `/chat/completions`. |
| `aws` | no | AWS config (Bedrock only): `region`, optional `endpoint_url`, and `auth` (static keys / `profile` / `assume_role`). |
| `federation` | no | Anthropic only, instead of `api_key`: `identity_token_file`, `federation_rule_id`, `organization_id`, and optional `service_account_id` and `workspace_id`. See [Workload Identity Federation](providers.md#workload-identity-federation). |
| `timeouts` | no | Per-provider timeout overrides |
| `circuit_breaker` | no | Per-provider circuit breaker overrides |
| `responses` | no | How [`POST /v1/responses`](api-reference.md#post-v1responses) reaches this provider: `translate` (default, every type) or `native` (`type: openai` only — the client's body is sent to `{base_url}/responses` unchanged except for `model`, and the answer is passed through). See [native Responses passthrough](providers.md#native-responses-api-passthrough). |

---

## models

Each model alias maps client requests to a provider pool with a routing strategy.

```yaml
models:
  - alias: "claude-sonnet"        # the model name clients send in requests
    routing:
      strategy: weighted          # round_robin | weighted | failover | random
      targets:
        - provider: anthropic-primary
          model_id: "claude-sonnet-4-20250514"
          weight: 70              # only required for weighted strategy
        - provider: anthropic-secondary
          model_id: "claude-sonnet-4-20250514"
          weight: 30
      fallback:                   # tried in order when all targets fail
        - provider: bedrock-us
          model_id: "anthropic.claude-3-5-sonnet-20241022-v2:0"
```

| Routing strategy | Behavior |
|---|---|
| `round_robin` | Cycles through available targets in order |
| `weighted` | Distributes traffic proportionally by weight |
| `failover` | Always uses the first available target |
| `random` | Picks a random available target per request |

See [Routing](routing.md) for details on circuit breakers and fallback behavior.

### Classified aliases

An alias has exactly one of `routing` or `classifier`. With `classifier`, a classifier from the top-level [`classifiers`](#classifiers) list picks one of the listed tiers per request.

A request to a classified alias is served by the alias of the tier the classifier chose, or by `fallback_alias` when the classifier fails, times out, answers with too little confidence, names a tier that is not listed, or is skipped because its circuit breaker is open. The classifier never fails a request. See [Classified aliases](routing.md#classified-aliases) for how such a request is handled.

```yaml
models:
  - alias: "auto"
    classifier:
      use: jev-main               # id of an entry in `classifiers`
      confidence_threshold: 0.6   # 0 to 1, default 0
      fallback_alias: smart
      shadow: false               # default
      tiers:
        simple:  { alias: fast,  when: "Short factual or chat" }
        complex: { alias: smart, when: "Multi-step reasoning or code" }
```

| Field | Required | Default | Description |
|---|---|---|---|
| `use` | yes | | Id of the classifier that decides |
| `tiers` | yes | | Tier name to `{ alias, when }`; at least one. `when` describes, in plain language, when the tier applies |
| `fallback_alias` | yes | | Alias that serves the request when the classifier gives no usable answer |
| `confidence_threshold` | no | `0` | Answers below this confidence go to `fallback_alias` |
| `shadow` | no | `false` | Classify and record the choice, but keep serving `fallback_alias` |

Every tier alias and `fallback_alias` must be a statically routed alias (one with `routing`); a classified alias cannot point at another classified alias.

---

## classifiers

Classifiers that classified aliases refer to with `use`. Ids must be unique.

```yaml
classifiers:
  - id: jev-main
    type: jev
    api_key: "${TYPESAFE_API_KEY}"
```

| Field | Required | Default | Description |
|---|---|---|---|
| `id` | yes | | Unique id |
| `type` | yes | | Backend; only `jev` ([TypeSafe](https://docs.typesafe.ai) System One) is supported |
| `api_key` | yes | | API key for the backend |
| `model` | no | `jev-latest` | Classifier model |
| `base_url` | no | `https://api.typesafe.ai` | Backend base URL; the gateway calls `POST {base_url}/v1/systemone` |
| `timeout_ms` | no | `500` | Time allowed for one classification. One attempt, no retries |
| `circuit_breaker` | no | `defaults.circuit_breaker` | Circuit breaker around the classifier itself; see [Classified aliases](routing.md#classified-aliases) |
| `max_input_chars` | no | `8000` | Cap on the request text sent to the classifier |
| `cache_ttl_secs` | no | `300` | How long a decision is reused for an identical input; `0` disables the cache |
| `cache_max_entries` | no | `10000` | Maximum number of cached decisions; `0` disables the cache |

---

## virtual_keys

Virtual keys are the credentials clients use to authenticate with Ferrox. Each key can be scoped to specific models and rate-limited independently.

```yaml
virtual_keys:
  - key: "${PROXY_KEY_APP}"     # the Bearer token clients send
    name: "my-app"              # unique name used in metrics/logs
    description: "Production app"   # optional
    allowed_models:
      - "claude-sonnet"
      - "gpt-4o"
    rate_limit:
      requests_per_minute: 120
      burst: 20
```

Use `allowed_models: ["*"]` to allow access to all model aliases.

See [Virtual Keys](virtual-keys.md) for more detail.

---

## rate_limiting

Controls how rate limit counters are stored. The default in-process memory backend is correct for single-instance deployments. Switch to Redis for accurate enforcement across horizontally scaled replicas.

```yaml
rate_limiting:
  backend: memory          # memory (default) | redis
```

**Redis backend:**

```yaml
rate_limiting:
  backend: redis
  redis_url: "redis://localhost:6379"   # required
  redis_key_prefix: "ferrox:rl:"       # optional; default shown
  redis_pool_size: 10                  # optional; default shown
  redis_fail_open: true                # optional; default shown
```

| Field | Required | Default | Description |
|---|---|---|---|
| `backend` | no | `memory` | Storage backend: `memory` or `redis` |
| `redis_url` | if redis | — | Redis connection URL |
| `redis_key_prefix` | no | `ferrox:rl:` | Key prefix in Redis |
| `redis_pool_size` | no | `10` | Async connection pool size |
| `redis_fail_open` | no | `true` | Allow requests when Redis is unavailable |

### Backend comparison

| | `memory` | `redis` |
|---|---|---|
| Accuracy | Per-instance | Shared across all replicas |
| Latency | Zero overhead | +1 Redis round-trip |
| Availability | Always available | Depends on Redis |
| Config change | None | Requires `redis_url` |

### Redis algorithm

The Redis backend uses the same token bucket as the memory backend, shared by all replicas: up to `burst` requests at once, refilled at `requests_per_minute`. It is one Lua script call per request, and needs Redis 4 or later.

> **Changed behaviour:** earlier versions ignored `burst` with the Redis backend and allowed `requests_per_minute` requests at once. Check that `burst` is high enough for your clients before you upgrade.

### Fail-open behaviour

When `redis_fail_open: true` (default), requests are **allowed** if Redis is unavailable or the Lua script errors. A warning is logged and `ferrox_ratelimit_backend_errors_total{backend="redis"}` is incremented. Set `redis_fail_open: false` to deny requests when Redis is down.

---

## trusted_issuers

Defines external JWT issuers whose tokens Ferrox will accept for authentication. Ferrox fetches each issuer's JWKS, caches the public keys, and validates signatures on incoming JWTs.

```yaml
trusted_issuers:
  - issuer: "https://accounts.google.com"
    jwks_uri: "https://www.googleapis.com/oauth2/v3/certs"
    audience: "my-ferrox-gateway"    # optional

  - issuer: "https://login.microsoftonline.com/<tenant>/v2.0"
    jwks_uri: "https://login.microsoftonline.com/<tenant>/discovery/v2.0/keys"

  - issuer: "https://your-okta-domain.okta.com/oauth2/default"
    jwks_uri: "https://your-okta-domain.okta.com/oauth2/default/v1/keys"
```

| Field | Required | Description |
|---|---|---|
| `issuer` | yes | Expected `iss` claim value — must match exactly |
| `jwks_uri` | yes | URL to fetch the JWKS public keys from |
| `audience` | no | Expected `aud` claim value. Tokens with another value, or without the claim, are rejected. Omit to skip validation |
| `algorithms` | no | Allowed signature algorithms, for example `["RS256", "ES256"]`. `HS*` can't be listed. When omitted, the issuer's keys decide |
| `trust_claims` | no | Whether the limits in the issuer's tokens are used as they are, see [Issuer policies](#issuer-policies). When omitted, works as `true` and logs a warning at startup |
| `policy` | with `trust_claims: false` | Limits for the issuer's tokens |

Each `issuer` can be listed only once.

### Issuer policies

To choose between a policy and token exchange, see [Tokens from other platforms](external-issuers.md).

With `trust_claims: true`, an issuer decides itself what its tokens may do, and a missing limit means unlimited. Use this only for issuers you control, such as ferrox-cp. For any other issuer, set `trust_claims: false` and a `policy`. Its tokens can then lower the limits, but never raise them.

```yaml
trusted_issuers:
  - issuer: "https://cp.example.com"
    jwks_uri: "https://cp.example.com/.well-known/jwks.json"
    audience: "ferrox"
    trust_claims: true

  - issuer: "https://partner.example.com"
    jwks_uri: "https://partner.example.com/.well-known/jwks.json"
    audience: "ferrox"
    trust_claims: false
    policy:
      allowed_models: ["fast", "smart"]
      default_rate_limit: { requests_per_minute: 60, burst: 10 }
      max_rate_limit: { requests_per_minute: 600, burst: 60 }
      default_token_budget: 100000
      max_token_budget: 1000000
      budget_period: monthly
```

`trust_claims: false` requires an `audience`, so that tokens made for other services can't be used.

| `policy` field | Required | Description |
|---|---|---|
| `allowed_models` | yes | Aliases the tokens may use, or `["*"]` |
| `default_rate_limit` | yes | Limit of a token without a rate limit claim |
| `max_rate_limit` | no | Highest limit a token can ask for (default: `default_rate_limit`) |
| `default_token_budget` | no | Budget of a token without a budget claim. When omitted, there is no budget. Requires `rate_limiting.backend: redis`, which enforces budgets |
| `max_token_budget` | no | Highest budget a token can ask for (default: `default_token_budget`) |
| `budget_period` | with a budget | `daily` or `monthly`. Periods are calendar days or months in UTC |

How the claims of such a token are used:

| Claim | Effect |
|---|---|
| `ferrox.allowed_models` | Only the models that `allowed_models` has too. An empty list allows none |
| `ferrox.rate_limit` | Lowered to `max_rate_limit`, each of the two numbers on its own |
| `ferrox.token_budget` | Lowered to `max_token_budget`. Ignored if the policy has no budget |
| `ferrox.tenant_id`, or else `sub` | Names the subject that the limits are counted for |
| `ferrox.client_id`, `ferrox.budget_period`, `ferrox.budget_anchor` | Ignored |

- The limits apply to each subject, and the issuer decides how many subjects it has. There is no limit for all of them together.
- A request needs 4096 free tokens in the budget before it runs, see [How a budget is charged](virtual-keys.md#how-a-budget-is-charged). A smaller budget, from the policy or a claim, allows no requests.
- Subjects of different issuers never share a limit, even if they have the same name, and don't share one with a virtual key or a control plane client.
- Logs and webhooks name the subject as `<issuer>|<subject>`. Metrics only name the issuer.
- The usage is not recorded in the control plane's database, since the subject is not one of its clients.

An unknown field in `policy` is an error.

### JWT claims

Clients pass a JWT as the Bearer token. Ferrox reads the following custom claims from the token payload:

> **Check the tokens of your external issuers.** Earlier versions of this page showed flat claim names such as `"ferrox/tenant_id"`. Ferrox ignores those and logs one warning per issuer, so tokens built that way have no model restriction, no rate limit and no token budget. The claims must be inside one `ferrox` object. Tokens issued by ferrox-cp are not affected.

| Claim | Type | Description |
|---|---|---|
| `ferrox.tenant_id` | string | Used as the rate limit bucket key |
| `ferrox.client_id` | string (UUID) | Client UUID from the control plane `clients` table |
| `ferrox.allowed_models` | `["*"]` or list | Models the token is permitted to use |
| `ferrox.rate_limit.requests_per_minute` | integer | Sustained rate limit |
| `ferrox.rate_limit.burst` | integer | Burst capacity |
| `ferrox.token_budget` | integer | Max tokens per budget period (omitted if unlimited) |
| `ferrox.budget_period` | string | `"daily"` or `"monthly"` (omitted if unlimited) |
| `ferrox.budget_anchor` | integer | Start of the first [budget period](virtual-keys.md#budget-periods), in Unix seconds |

All Ferrox-specific claims are optional. If `ferrox.allowed_models` is absent, the token may access all aliases. Budget claims are set automatically when a client has a token budget configured in the control plane.

See [Virtual Keys](virtual-keys.md) for a comparison of static keys vs JWT auth.

---

## usage_database_url

PostgreSQL connection URL for persisting per-request token usage to the `usage_log` table. This should point to the same database used by ferrox-cp.

```yaml
usage_database_url: "${USAGE_DATABASE_URL}"
```

When set, the gateway writes usage records (client, model, provider, prompt/completion tokens, latency) to PostgreSQL via an async batched writer. Records are flushed every 5 seconds or every 100 records, whichever comes first.

Only records of clients that exist in ferrox-cp are saved. If you use a separate database role for the gateway, it needs `INSERT` on `usage_log`, `USAGE` on its ID sequence, and `SELECT` on the `id` column of `clients`.

When absent, usage recording is silently disabled with zero overhead.

| Feature | Requires `usage_database_url` |
|---|---|
| Per-client usage dashboards in admin UI | yes |
| `GET /api/clients/:id/usage` endpoint | yes |
| Soft budget enforcement (periodic revocation) | yes |
| Real-time budget enforcement (Redis) | no (uses Redis counters) |

---

## event_endpoints

Webhook endpoints that receive async push notifications for per-request token usage. Use this to integrate real-time billing, analytics, or monitoring systems without polling.

```yaml
event_endpoints:
  - name: "billing-webhook"
    url: "${BILLING_WEBHOOK_URL}"
    token: "${BILLING_WEBHOOK_TOKEN}"
    events: ["token_usage"]

  - name: "analytics"
    url: "https://analytics.internal/ingest"
    token: "${ANALYTICS_TOKEN}"
    events: ["token_usage"]
```

| Field | Required | Description |
|---|---|---|
| `name` | yes | Unique identifier (used in logs and Prometheus metrics) |
| `url` | yes | HTTP(S) URL to POST events to |
| `token` | yes | Bearer token sent in the `Authorization` header |
| `events` | yes | Event types to subscribe to (currently: `token_usage`) |

### Delivery behaviour

- **Fully async** — events flow through an internal buffer to a background task. Zero latency added to the request path.
- **Per-endpoint isolation** — each delivery runs independently. A slow or failing endpoint does not block others.
- **Retry with backoff** — 3 attempts (1s → 2s → 4s). On persistent failure, the event is dropped and `ferrox_webhook_errors_total{endpoint}` is incremented.
- **Bounded concurrency** — at most 256 concurrent delivery tasks to prevent resource exhaustion under load.
- **Non-blocking buffer** — if the internal event buffer (10,000 slots) is full, new events are dropped with a warning log.

### Event payload

Each event is sent as an HTTP POST with `Content-Type: application/json` and `Authorization: Bearer <token>`:

```json
{
  "event": "token_usage",
  "request_id": "550e8400-e29b-41d4-a716-446655440000",
  "client_id": "2a2bfb93-99af-414f-99cb-1891435c0806",
  "key_name": "my-app",
  "model": "claude-sonnet",
  "provider": "anthropic-primary",
  "prompt_tokens": 120,
  "completion_tokens": 80,
  "total_tokens": 200,
  "cache_read_tokens": 3968,
  "cache_write_tokens": 100,
  "latency_ms": 843,
  "timestamp": "2026-04-06T15:36:12.471Z"
}
```

`cache_read_tokens` and `cache_write_tokens` are prompt-cache counters, reported
separately from `prompt_tokens`. Each is **omitted entirely** when the provider
reported no usage of that kind, so payloads for non-caching requests are
unchanged.

The `request_id` field is unique per request and can be used for idempotent processing on the receiver side.

#### Classified requests

A request to a [classified alias](#classified-aliases) adds its routing decision to the payload. `model` is still the alias that served the request; `requested_model` is the classified alias the client asked for:

```json
{
  "event": "token_usage",
  "request_id": "550e8400-e29b-41d4-a716-446655440000",
  "client_id": "2a2bfb93-99af-414f-99cb-1891435c0806",
  "key_name": "my-app",
  "model": "claude-haiku",
  "provider": "anthropic-primary",
  "prompt_tokens": 120,
  "completion_tokens": 80,
  "total_tokens": 200,
  "latency_ms": 843,
  "timestamp": "2026-10-06T15:36:12.471Z",
  "requested_model": "auto",
  "routing_reason": "classified",
  "classifier_confidence": 0.93,
  "classifier_latency_ms": 84,
  "classifier_input_tokens": 31,
  "classifier_model": "jev-1.13.0"
}
```

| Field | Present | Description |
|---|---|---|
| `requested_model` | Every classified request | The classified alias the client asked for |
| `routing_reason` | Every classified request | Why `model` served it: one of the eight [reasons](routing.md#classified-aliases) |
| `classifier_latency_ms` | Every classified request | Time spent on classification, input extraction included. Near `0` when the classifier was not called |
| `classifier_confidence` | When the classifier answered and its backend reports a confidence | Confidence in the answer, `0` to `1` |
| `classifier_input_tokens` | When the classifier answered | Tokens the classifier billed for this request; `0` for an answer read from the decision cache |
| `classifier_model` | When the classifier answered | The classifier model that answered, as the backend names it (a resolved version such as `jev-1.13.0`, not the configured `jev-latest`) |

The classifier answered when `routing_reason` is `classified`, `shadow` or `low_confidence`, and for an `unknown_choice` whose answer the backend returned. It did not for `timeout`, `error`, `breaker_open` and `opt_out`, where the last three fields are left out. The tier the classifier named is not part of the payload; it is in the `Classified request` log line and the `tier` label of `ferrox_classifier_decisions_total` (see [Observability](observability.md#classifier-metrics)).

All six fields are **omitted entirely** for a request to a statically routed alias, so those payloads are unchanged.

The same six values are stored in `usage_log` as nullable columns of the same names: `NULL` where the payload omits the field. Classifier tokens are recorded there for cost tracking only. They are never added to `prompt_tokens` or `total_tokens`, and never charged to a client's [token budget](virtual-keys.md#how-a-budget-is-charged).

### Reliability

Webhooks are best-effort. The `usage_log` database (when `usage_database_url` is configured) remains the durable source of truth. Receivers can reconcile against the usage API for any missed webhook events.

---

## jwks_cache_ttl_secs

How long to cache JWKS public keys (in seconds). Ferrox proactively refreshes keys in the background at 80% of this interval. On refresh failure, the stale cache is served until the next successful refresh.

```yaml
jwks_cache_ttl_secs: 300   # default
```

| Value | Behaviour |
|---|---|
| `300` (default) | Keys are refreshed every ~4 minutes; served stale on failure |
| `3600` | Refresh every ~48 minutes; reduces external calls for stable key sets |
| `60` | Aggressive refresh; use during key rotation events |

---

## Environment variable interpolation

All string values support `${VAR}` and `${VAR:-default}` syntax:

| Syntax | Behavior |
|---|---|
| `${VAR}` | Substitutes the value of `VAR`; errors if unset |
| `${VAR:-default}` | Uses `default` when `VAR` is unset or empty |

Interpolation happens on the already-parsed YAML tree. Values containing YAML special characters (`:`, `{`, `#`, etc.) are safe to inject.
