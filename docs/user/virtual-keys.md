# Virtual Keys and Authentication

Ferrox supports two authentication mechanisms. Both use the standard HTTP Bearer token header and can be used simultaneously.

| Method | How it works | Best for |
|---|---|---|
| **Static virtual keys** | Pre-shared opaque strings defined in `virtual_keys` config | Simple setups, self-hosted teams, CI/CD |
| **JWKS JWT** | Signed JWT validated against a trusted issuer's public keys | Enterprise IdP (Okta, Azure AD, Google), microservices with existing identity |

---

## Static virtual keys

Virtual keys are pre-shared opaque strings configured in YAML. Each key can be scoped to specific models and rate-limited independently.

Ferrox itself does not call upstream providers with these keys. Each virtual key maps to one or more upstream provider API keys through the routing config.

## Configuration

```yaml
virtual_keys:
  - key: "${PROXY_KEY_APP}"     # Bearer token clients send in Authorization header
    name: "my-app"              # unique name; appears in logs and metrics
    description: "Production API"
    allowed_models:
      - "claude-sonnet"
      - "gpt-4o"
    rate_limit:
      requests_per_minute: 120
      burst: 20
```

## Authentication

Clients authenticate with a standard HTTP Bearer token:

```
Authorization: Bearer <virtual-key>
```

Requests without this header, or with an unrecognized key, receive a `401 Unauthorized` response.

## Model access control

`allowed_models` is a list of model aliases the key is permitted to use. Set to `["*"]` to allow all configured aliases.

```yaml
allowed_models: ["*"]                         # all aliases
allowed_models: ["claude-sonnet", "gpt-4o"]   # specific aliases only
```

Requests to a model alias not in the list receive a `403 Forbidden` response.

For a [classified alias](routing.md#classified-aliases), the list is checked against the alias the client asked for only. A key allowed `auto` is served by any of its tiers and by its `fallback_alias`, even when the key may not request those aliases by name. A key not allowed `auto` gets `403` before the classifier runs.

## Rate limiting

Each virtual key can be independently rate-limited. Ferrox uses a token bucket per key.

```yaml
rate_limit:
  requests_per_minute: 120   # sustained throughput
  burst: 20                  # max instantaneous burst
```

When the bucket is empty, the request is rejected immediately with `429 Too Many Requests`. The `Retry-After` header says how many seconds to wait.

The `burst` value sets the bucket capacity. A fully-charged bucket allows `burst` requests instantly before the sustained limit applies.

A changed limit applies from the first request that carries it, for example in a client's new JWT. Requests already made still count, so a change does not give a fresh burst.

JWTs with the same `tenant_id` share one bucket, so give them the same limit. Otherwise a busy client with the larger limit can cause almost every request of the other to be rejected.

If `requests_per_minute` or `burst` is `0`, every request is rejected.

### Single-instance vs distributed

By default, rate limiting is **per-instance** (in-process memory). Under horizontal scaling each replica tracks its own counters independently — a client reaching N replicas effectively gets N× the configured limit.

For accurate distributed enforcement, configure the Redis backend:

```yaml
rate_limiting:
  backend: redis
  redis_url: "${REDIS_URL}"
```

All replicas then share counters via Redis. See [Configuration → rate_limiting](configuration.md#rate_limiting) for the full reference.

### Disabling rate limiting

Omit the `rate_limit` field to remove limits for a key:

```yaml
virtual_keys:
  - key: "${PROXY_KEY_INTERNAL}"
    name: "internal-batch-job"
    allowed_models: ["*"]
    # no rate_limit
```

## Example: multi-tenant setup

```yaml
virtual_keys:
  # Internal service: unrestricted access
  - key: "${KEY_INTERNAL}"
    name: "data-pipeline"
    allowed_models: ["*"]

  # Customer A: claude only, 60 rpm
  - key: "${KEY_CUSTOMER_A}"
    name: "customer-a"
    allowed_models: ["claude-sonnet", "claude-haiku"]
    rate_limit:
      requests_per_minute: 60
      burst: 10

  # Customer B: limited to cheap models, 30 rpm
  - key: "${KEY_CUSTOMER_B}"
    name: "customer-b"
    allowed_models: ["claude-haiku", "gemini-flash"]
    rate_limit:
      requests_per_minute: 30
      burst: 5
```

---

## JWT authentication

For teams with an existing identity provider (Okta, Azure AD, Google, Auth0), Ferrox can validate JWTs directly. No pre-shared key distribution required.

### Setup

1. Add one or more `trusted_issuers` entries pointing to your IdP's JWKS URI:

```yaml
trusted_issuers:
  - issuer: "https://your-okta-domain.okta.com/oauth2/default"
    jwks_uri: "https://your-okta-domain.okta.com/oauth2/default/v1/keys"
    audience: "my-ferrox-gateway"   # optional but recommended
    trust_claims: true              # the limits in the tokens are used as they are
```

2. Clients present the JWT as a Bearer token — no changes to the Authorization header format:

```
Authorization: Bearer eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCJ9...
```

`trust_claims: true` lets the issuer decide what its tokens may do. For an issuer you don't control, set limits that its tokens can't exceed, see [Issuer policies](configuration.md#issuer-policies).

A token must have an `exp` claim. If it has an `nbf` claim, it is rejected before that time. Both allow for clocks that differ by up to 60 seconds.

For partners that sign their own tokens, see [Tokens from other platforms](external-issuers.md).

### Custom claims

Ferrox reads optional custom claims from a `ferrox` object in the JWT payload to control access and rate limiting:

```json
{
  "iss": "https://your-okta-domain.okta.com/oauth2/default",
  "sub": "service-account-123",
  "ferrox": {
    "tenant_id": "team-backend",
    "client_id": "550e8400-e29b-41d4-a716-446655440000",
    "allowed_models": ["claude-sonnet", "gpt-4o"],
    "rate_limit": {
      "requests_per_minute": 120,
      "burst": 20
    },
    "token_budget": 500000,
    "budget_period": "monthly",
    "budget_anchor": 1735689600
  }
}
```

> **Check the tokens of your external issuers.** Earlier versions of this page showed flat claim names such as `"ferrox/tenant_id"`. Ferrox ignores those and logs one warning per issuer, so tokens built that way have no model restriction, no rate limit and no token budget. The claims must be inside one `ferrox` object. Tokens issued by ferrox-cp are not affected.

| Claim | Type | Default if absent |
|---|---|---|
| `ferrox.tenant_id` | string | Uses `sub` as bucket key |
| `ferrox.client_id` | string (UUID) | None — usage not attributed to a CP client |
| `ferrox.allowed_models` | list or `["*"]` | All aliases allowed |
| `ferrox.rate_limit.requests_per_minute` | integer | No rate limit |
| `ferrox.rate_limit.burst` | integer | No rate limit |
| `ferrox.token_budget` | integer | No budget enforcement |
| `ferrox.budget_period` | string (`"daily"` or `"monthly"`) | No budget enforcement |
| `ferrox.budget_anchor` | integer (Unix seconds) | The period starts with the first request, see [Budget periods](#budget-periods) |

### How a budget is charged

With a Redis-backed budget, each inference request (`POST /v1/chat/completions`,
`/v1/responses`, `/anthropic/v1/messages`) reserves 4096 tokens before it runs.
The request is rejected with `429` if that reservation would exceed the budget,
with a `Retry-After` header that says when the budget resets.
Once a response comes back with usage, the reservation is replaced by the actual
token count. A request that fails before a provider answers is refunded in full.
That covers a rejected body, a disallowed model, an unknown alias, every target
failing, and a client that disconnects while it waits. The model listings
(`GET /v1/models`, `GET /anthropic/v1/models`) reserve nothing. If a provider
answers without reporting usage, the 4096-token reservation stays charged.

On a [classified alias](routing.md#classified-aliases), the tokens the classifier
itself uses are recorded with the request but never charged to the budget.

### Budget periods

`ferrox.budget_anchor` is the time a client's first budget period started. Later periods start a whole number of days or calendar months after it, in UTC. A monthly budget that started on the 31st starts on the last day of a shorter month. The gateway's count of used tokens starts again from zero with each period, without a new token.

The control plane also revokes a client whose recorded usage goes over its budget. It becomes active again by itself, usually within a minute, once it is within its budget: when the next period starts, or when the budget is raised or removed. A client that was revoked by hand stays revoked until someone reactivates it.

The control plane sets the anchor when:

- a client gets a budget
- its `budget_period` changes (changing only `token_budget` does not start a new period)
- it is reactivated

Tokens issued before that keep the old anchor, so a reactivated client needs a new token.

Without the claim, a period starts with the first request and lasts 1 or 31 days.

### Key rotation

Ferrox caches JWKS keys and refreshes them in the background (see `jwks_cache_ttl_secs`). During a key rotation:
- New keys are picked up automatically within one TTL cycle (default: 5 minutes).
- If a kid is not found in the current cache, Ferrox immediately fetches fresh keys before failing the request. It does this at most once every 5 seconds per issuer, so that made-up kids can't flood the issuer.
- On refresh failure, the stale cache is served so existing valid tokens continue to work.

See [Configuration](configuration.md#trusted_issuers) for the full reference.

---

## Metrics

Ferrox records the following metrics per key:

- `ferrox_requests_total{key_name=...}` - requests dispatched
- `ferrox_rate_limited_total{key_name=...}` - requests rejected by rate limiter

See [Observability](observability.md) for the full metrics reference.
