# Routing

Ferrox routes each model alias to a pool of provider targets. The pool has a primary strategy and an optional fallback chain.

## Request dispatch flow

```mermaid
flowchart TD
    A[Incoming request] --> B{Primary target available?}
    B -- yes --> C[Send to primary target]
    C --> D{Success?}
    D -- yes --> E[Return response]
    D -- no, fails over --> F[Record failure on circuit breaker]
    F --> G{Fallback chain empty?}
    G -- no --> H[Try next fallback in order]
    H --> D
    G -- yes --> I[Return the error]
    B -- no, all open --> G
```

When no target could serve the request, the error the client gets depends on what was tried:

- **Only the primary target:** its own error, after retries. This is the case when the model has no fallback, or when no fallback can take the request because its circuit breaker is open. The provider's status and message are passed on (such as `429` or `503`), a timeout is a `504`, a connection that could not be made is a `502`, and a missing [federated](providers.md#workload-identity-federation) or AWS credential is a `503`.
- **The primary and at least one fallback:** a generic `502`. The error of each target is in the log.
- **No target at all,** because every circuit breaker is open: a generic `502`.

A provider's message is passed on as the provider wrote it, so it can name your account there, for example an OpenAI organization id in a rate-limit error. AWS account ids and ARNs are removed.

## Classified aliases

An alias configured with `classifier` instead of `routing` has no pool of its own. For each request a classifier reads the conversation and picks one of the alias's tiers, and the request is then handled exactly like one sent to that tier's alias: same strategy, retries, fallback chain and circuit breakers. See [Classified aliases](configuration.md#classified-aliases) for the configuration.

| Outcome (`reason`) | Served by |
|---|---|
| `classified`: the classifier chose a listed tier | That tier's alias |
| `low_confidence`: the answer's confidence is below `confidence_threshold` | `fallback_alias` |
| `timeout`: no answer within the classifier's `timeout_ms` | `fallback_alias` |
| `error`: the classifier failed, or the request has no user text | `fallback_alias` |
| `unknown_choice`: the answer names a tier that is not listed | `fallback_alias` |
| `breaker_open`: the classifier's circuit breaker is open, so it was not called | `fallback_alias` |
| `shadow`: the alias has `shadow: true` and the classifier chose a listed tier with enough confidence | `fallback_alias` |
| `opt_out`: the request carries `x-ferrox-classifier: skip`, so the classifier was not called | `fallback_alias` |

The classifier is tried once and never fails a request. Each classified request logs one `Classified request` line with the requested alias, the served alias and the reason.

**Classifier circuit breaker.** Each classifier has its own circuit breaker (`classifiers[].circuit_breaker`, defaulting to `defaults.circuit_breaker`), shared by every alias that uses it. Timeouts, connection errors and `408`, `429` or `5xx` responses count as failures. Once it opens, requests skip the classifier and go straight to `fallback_alias`, so a classifier that is down stops adding its `timeout_ms` to every request; after `recovery_timeout_secs` a single request probes it. A response that shows a misconfiguration rather than an outage (`401` for a wrong key, `422` for a request the backend rejects) is logged at error level and does not count against the breaker. The breaker reports `ferrox_circuit_breaker_state` and `ferrox_circuit_breaker_trips_total` with `provider="classifier:<id>"` (and an empty `model_alias`).

**Decision cache.** Each gateway instance keeps a classifier's followed answers in memory for `cache_ttl_secs` (at most `cache_max_entries` of them), keyed by a SHA-256 digest of the requested alias, the classifier and its model, the alias's tiers and their `when` texts, and the text the classifier would be sent. A request whose digest is already there is routed by the stored answer without calling the classifier, also while the classifier's circuit breaker is open, and its log line carries `cached=true`. The confidence threshold and `shadow` apply to a stored answer as they do to a fresh one. Timeouts, errors, unknown tiers and low-confidence answers are never stored, and neither is any request text. `ferrox_classifier_cache_hits_total` and `ferrox_classifier_cache_misses_total` count the lookups per classifier.

**The `jev` backend.** One `POST {base_url}/v1/systemone` per classified request that is not served from the decision cache, asking a single `choice` question whose options are the tier names, each described by its `when` text. The gateway never logs or returns the body of an error response from the classifier, only its HTTP status and `x-typesafe-request-id`.

**Rolling out with shadow mode.** With `shadow: true` the classifier is called for every request as usual, and `fallback_alias` serves all of them. An answer that would have been followed is recorded as `shadow`; every other outcome keeps its own reason. Shadow mode therefore costs a classifier call and its latency per request while changing nothing about which model answers. The rate of `reason="shadow"` in `ferrox_classifier_decisions_total` is the share of requests whose answer would be followed once the alias goes live, and the metric's `tier` label and the `Classified request` log line name the tier. Only the tiers whose alias differs from `fallback_alias` would change which model answers: with `fallback_alias: smart` and tiers `simple` → `fast` and `complex` → `smart`, the requests that going live moves are those counted under `reason="shadow", tier="simple"`. The tier is not stored in `usage_log`. Set `shadow: false` to go live.

**Skipping the classifier per request.** A client can send `x-ferrox-classifier: skip` (the value is case-insensitive) to have a classified alias served by its `fallback_alias` without the classifier being called. The request is recorded as `opt_out`. It needs no extra authorization, because it can only reach the fallback the operator chose for that alias. The header wins over `shadow`, is checked before the decision cache and the circuit breaker, and sends nothing to the classifier. Any other value is ignored, and so is the header on a statically routed alias.

**Data handling: what the classifier sees.** Enabling a classified alias sends part of each request to a third party: the text below leaves the gateway for the classifier's `base_url`, which is TypeSafe (`https://api.typesafe.ai`) unless you changed it. Only text is sent: the last user message and as many of the user and assistant turns before it as fit in the classifier's `max_input_chars`. A last user message longer than the cap is cut to its final `max_input_chars` characters. Images, tool calls, tool results and the system prompt (`system` and `developer` messages, Responses `instructions`) are never sent. The same rules apply on all three inbound endpoints. Nothing is sent for a request that opts out, hits the decision cache, or arrives while the classifier's circuit breaker is open. The gateway itself keeps no request text: the decision cache holds a digest and the answer.

**Authorization.** `allowed_models` is checked against the alias the client asked for, before the classifier runs. A key allowed `auto` is served by whichever tier is chosen, even if it may not request that tier's alias by name; a key not allowed `auto` gets `403` and the classifier is not called.

**Accounting.** Request logs, request metrics and the `model` of a usage record carry the alias that served the request (the tier's or the fallback's), so cost and latency are attributed to the model that did the work. The classified alias the client asked for is recorded next to it: as `requested_model`, with the reason and the classifier's confidence, latency, tokens and model, in the `usage_log` row and the `token_usage` webhook (see [Classified requests](configuration.md#classified-requests)), and as the `alias` label of `ferrox_classifier_decisions_total` (see [Classifier metrics](observability.md#classifier-metrics)). The client sees the served alias in the `x-ferrox-routed-model` response header on every successful response.

**The `model` field of the response.** A classified alias changes nothing here; each endpoint reports what it reports for a statically routed alias:

| Endpoint | Non-streaming | Streaming |
|---|---|---|
| `POST /v1/chat/completions` | The upstream's model id | The upstream's model id |
| `POST /v1/responses` | The requested alias (the upstream's model id from a `responses: native` provider) | Same |
| `POST /anthropic/v1/messages` | The upstream's model id | The requested alias |

## Routing strategies

### round_robin

Cycles through available targets in order. Best for spreading load across targets with similar capacity.

```yaml
routing:
  strategy: round_robin
  targets:
    - provider: anthropic-key-1
      model_id: claude-sonnet-4-20250514
    - provider: anthropic-key-2
      model_id: claude-sonnet-4-20250514
```

### weighted

Distributes traffic proportionally by weight. Weights are reduced by their GCD and expanded into a slot array at startup; there is no runtime division.

```yaml
routing:
  strategy: weighted
  targets:
    - provider: anthropic-primary
      model_id: claude-sonnet-4-20250514
      weight: 70
    - provider: anthropic-secondary
      model_id: claude-sonnet-4-20250514
      weight: 30
```

All targets must have a `weight` when using this strategy.

### failover

Always sends to the first available target. Moves to the next only when the current one is unavailable (circuit open).

```yaml
routing:
  strategy: failover
  targets:
    - provider: anthropic-primary
      model_id: claude-opus-4-20250514
```

### random

Picks a random available target for each request. Useful for distributing load without strict ordering.

```yaml
routing:
  strategy: random
  targets:
    - provider: provider-a
      model_id: some-model
    - provider: provider-b
      model_id: some-model
```

---

## Fallback chains

When all primary targets fail (or their circuit breakers are open), Ferrox tries the fallback list in order.

```yaml
models:
  - alias: claude-sonnet
    routing:
      strategy: weighted
      targets:
        - provider: anthropic-primary
          model_id: claude-sonnet-4-20250514
          weight: 70
        - provider: anthropic-secondary
          model_id: claude-sonnet-4-20250514
          weight: 30
      fallback:
        - provider: bedrock-us
          model_id: anthropic.claude-3-5-sonnet-20241022-v2:0
```

Fallback targets also have individual circuit breakers. A fallback with an open circuit is skipped.

---

## Circuit breakers

Each provider-model combination has an independent circuit breaker. It prevents cascading failures by stopping requests to a provider that is consistently failing.

### State machine

```mermaid
stateDiagram-v2
    [*] --> Closed

    Closed --> Open : failures >= threshold
    Open --> HalfOpen : recovery_timeout elapsed
    HalfOpen --> Closed : probe succeeds (>= success_threshold)
    HalfOpen --> Open : probe fails
```

### States

| State | Behavior |
|---|---|
| **Closed** | Normal operation. Failures are counted. |
| **Open** | All requests to this target are rejected immediately. |
| **HalfOpen** | One probe request is allowed through. Success closes the circuit; failure re-opens it. |

Only one probe request is permitted at a time in HalfOpen state, preventing a thundering herd on recovery.

A probe that ends without a verdict on the target (an upstream error that does not trigger failover, such as a `400`, or a client that disconnects mid-request) counts as neither success nor failure: the circuit stays HalfOpen and the next request probes again.

### Configuration

```yaml
defaults:
  circuit_breaker:
    failure_threshold: 5      # consecutive failures before opening
    success_threshold: 2      # successful probes needed to close
    recovery_timeout_secs: 30 # how long to wait before trying a probe
```

Per-provider overrides are supported; see [Configuration](configuration.md).

---

## Retries

Before trying the fallback chain, Ferrox retries the same target for transient errors. Backoff is exponential with optional jitter.

Backoff formula: `min(initial_ms * 2^attempt, max_ms) + random(0, initial_ms)`

```yaml
defaults:
  retry:
    max_attempts: 3
    initial_backoff_ms: 100
    max_backoff_ms: 2000
    jitter: true
```

When a provider's error has a `Retry-After` header, Ferrox respects it. It waits at least that long before the next attempt. If the header asks for longer than `max_backoff_ms`, Ferrox does not retry that target and moves on to the fallback chain at once.

### Retryable errors

| Error | Retried on the same target? | Fails over? |
|---|---|---|
| Upstream timeout or failed connection | yes | yes |
| Circuit open | no, the target is skipped | yes |
| Provider 5xx | yes | yes |
| Provider 429 | yes | yes |
| Provider 403 | no | yes |
| No usable [federated](providers.md#workload-identity-federation) or AWS credential | no | yes |
| Provider 401, 404 | no | no |
| Rate limited (local) | no | no |
| Any error after a stream has started | no | no |

A provider's 403 fails over because some providers report an exhausted plan that way. An error that does not fail over is returned to the client immediately.
