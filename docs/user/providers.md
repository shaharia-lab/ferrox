# Providers

Ferrox supports five provider types. Each can appear multiple times in the config with different API keys or base URLs.

## Anthropic

```yaml
providers:
  - name: anthropic-primary
    type: anthropic
    api_key: "${ANTHROPIC_API_KEY}"
    base_url: "https://api.anthropic.com"   # default; override for proxies
```

**Supported features:** chat completions, streaming, tool use, vision (image parts), system prompts.

Ferrox automatically handles the Anthropic Messages API format differences: it extracts the system prompt, converts content parts, and maps stop reasons.

**Required env var:** `ANTHROPIC_API_KEY` (not needed with federation, below)

### Workload Identity Federation

Instead of a long-lived API key, Ferrox can use [Workload Identity Federation](https://platform.claude.com/docs/en/manage-claude/workload-identity-federation): it exchanges an OIDC identity token, which your platform issues to the workload, for a short-lived Claude API token, and renews it before it expires.

```yaml
providers:
  - name: anthropic-federated
    type: anthropic
    federation:
      identity_token_file: /var/run/secrets/anthropic.com/token
      federation_rule_id: "${ANTHROPIC_FEDERATION_RULE_ID}"     # fdrl_...
      organization_id: "${ANTHROPIC_ORGANIZATION_ID}"
      # service_account_id: "${ANTHROPIC_SERVICE_ACCOUNT_ID}"   # svac_..., optional
      # workspace_id: "${ANTHROPIC_WORKSPACE_ID}"               # wrkspc_..., required if the rule covers several workspaces
```

A provider has either `api_key` or `federation`, not both. The token is requested from `{base_url}/v1/oauth/token`.

**Setup on Kubernetes**

1. In the Claude Console, register your cluster as a federation issuer and create a rule matching the pod's service account. See [Anthropic's Kubernetes guide](https://platform.claude.com/docs/en/manage-claude/wif-providers/kubernetes).
2. Mount a projected service-account token into the Ferrox pod:

   ```yaml
   volumes:
     - name: anthropic-token
       projected:
         sources:
           - serviceAccountToken:
               audience: https://api.anthropic.com
               expirationSeconds: 600
               path: token
   containers:
     - name: ferrox
       volumeMounts:
         - name: anthropic-token
           mountPath: /var/run/secrets/anthropic.com
           readOnly: true
   ```

**Token lifetimes.** By default Anthropic accepts each identity token only once, so a renewal needs the platform to have rotated the file since the last one. Ferrox starts trying to renew halfway through the Claude token's life. Give the rule a lifetime well above the rotation interval: with `expirationSeconds: 600`, set the rule's `token_lifetime_seconds` to `3600`. Anthropic caps the result at twice the identity token's remaining life, so the Claude token lasts up to about 20 minutes while the file is rotated about every 8 to 10. Ferrox never sends an identity token twice once Anthropic has answered for it, so the file has to be rotated even if you disable the issuer's `check_jti`.

**One file per provider.** Two providers cannot share an `identity_token_file`. Project a separate token for each.

**When no token is available**, requests go to the model's fallback targets and count as failures for the circuit breaker. A model with no fallback answers `503`, and once the circuit breaker has opened, the usual `502` until it lets a probe through. Other providers are not affected.

**Restarts.** The Claude token is kept in memory only. If the Ferrox process restarts while the file still holds an identity token it already exchanged, as when a container crashes inside a running pod, this provider is unavailable until the file is rotated. A new pod gets a new identity token and is not affected. Keep `expirationSeconds` short and configure a fallback to limit the effect.

**Troubleshooting.** Ferrox logs the status and `request_id` of a refused exchange, never the response or either token:

- `400`: an ID in the `federation` block is malformed. The Claude Console keeps no record of these.
- `401`: Anthropic denied the identity token. The reason is in the Claude Console under Workload identity, in the authentication history, for example `workspace_id_required` when the rule covers several workspaces and `workspace_id` is not set. If there is no entry, the `federation_rule_id` is usually wrong.

See the [credential metrics](observability.md#provider-credential-metrics) for monitoring.

---

## OpenAI

```yaml
providers:
  - name: openai-primary
    type: openai
    api_key: "${OPENAI_API_KEY}"
    base_url: "https://api.openai.com/v1"
```

Because Ferrox exposes an OpenAI-compatible API, requests are forwarded with minimal transformation. For streaming, Ferrox injects `stream_options: {include_usage: true}` to get token counts in the final chunk.

**Compatible with any OpenAI-compatible API** (Azure OpenAI, local models via LiteLLM, Ollama, etc.) by setting `base_url`.

> **`base_url` convention:** the value must include the API version segment.
> The adapter appends only `/chat/completions`, so the full request URL is
> `{base_url}/chat/completions`.  Examples:
> - OpenAI: `https://api.openai.com/v1`
> - Ollama: `http://localhost:11434/v1`
> - Azure OpenAI: `https://<resource>.openai.azure.com/openai/deployments/<deployment>/`

**Required env var:** `OPENAI_API_KEY`

### Native Responses API passthrough

By default, [`POST /v1/responses`](api-reference.md#post-v1responses) is translated to Chat Completions for every provider, and the answer is translated back. That is lossy by nature. An upstream that implements the Responses API itself (OpenAI, Kimi, xAI, OpenRouter, Azure OpenAI) can take the client's request as-is instead:

```yaml
providers:
  - name: kimi
    type: openai
    api_key: "${KIMI_API_KEY}"
    base_url: "https://api.moonshot.ai/v1"
    responses: native        # default: translate
```

With `responses: native`, a `/v1/responses` request routed to this provider is sent to `{base_url}/responses` with its body unchanged except for `model` (replaced by the target's `model_id`). The upstream's `response` object or SSE event stream is passed through verbatim. Ferrox reads only the token usage, from the body or from the terminal `response.completed` / `response.incomplete` / `response.failed` event, for metrics, `usage_log`, budgets and webhooks.

- **Full fidelity.** Hosted built-in tools, `reasoning.encrypted_content`, file inputs and fields newer than Ferrox reach the upstream. None of them can be translated, so on a mixed alias a request that uses them is served only by the native targets. A translate-only target is skipped without touching its circuit breaker, and the request gets a `400` when no native target can take it.
- **Mixed routing.** Each attempt is decided by its target, so failover from a native target to a translate-only one (e.g. Kimi → GLM) still returns a valid Responses answer, just a translated one.
- **Still stateless.** `previous_response_id`, `conversation`, `prompt` and `background: true` are rejected with a `400`, and so is `store: true` on an alias with a native target. When `store` is omitted, the upstream's default applies (OpenAI stores responses by default), so send `store: false` if that matters.
- **Upstream ids.** The `resp_…` ids and the `model` field come from the upstream, not from Ferrox.
- **Security.** The body is sent with the provider's `api_key`, so any virtual key allowed on the alias can reach what that upstream account holds: files and vector stores by id (`input_file`, `input_image` by `file_id`, `file_search`), and hosted tools (`web_search`, `code_interpreter`, `mcp`, …) that run and bill there. The translate path rejects all of these. Give each native provider a dedicated upstream key or project rather than one shared with other workloads or tenants.
- Only `type: openai` providers accept `responses: native`; the Chat Completions surfaces are unaffected by it.

---

## Gemini

```yaml
providers:
  - name: gemini-primary
    type: gemini
    api_key: "${GEMINI_API_KEY}"
    base_url: "https://generativelanguage.googleapis.com"
```

Ferrox maps the OpenAI message format to Gemini's `generateContent` / `streamGenerateContent` APIs. Role mapping: `assistant` becomes `model`, system messages become `systemInstruction`.

**Required env var:** `GEMINI_API_KEY`

---

## AWS Bedrock

Ferrox talks to Bedrock through the **Converse API**, so it supports **all
Bedrock model families** — Anthropic Claude, Amazon Nova/Titan, Meta Llama,
Mistral, Cohere, and others — not just Claude. Tool calling, multimodal image
inputs (see note below), and streaming all translate through the same path.

### Minimal (default credential chain)

```yaml
providers:
  - name: bedrock-us
    type: bedrock
    aws:
      region: "${AWS_REGION:-us-east-1}"
```

With no `aws.auth` block, credentials come from the standard AWS default chain:
environment variables (`AWS_ACCESS_KEY_ID` / `AWS_SECRET_ACCESS_KEY` /
`AWS_SESSION_TOKEN`), `~/.aws/credentials` + `~/.aws/config` (incl. SSO), and
EC2/ECS/EKS instance roles / IRSA — the same resolution as the AWS CLI/SDKs.

### Authentication modes

Set **exactly one** base source under `aws.auth` (or omit `auth` for the default
chain). `assume_role` can layer an STS AssumeRole on top of any base source.
Always pass secrets via environment-variable interpolation — never inline them.

**Static credentials**

```yaml
    aws:
      region: us-east-1
      auth:
        access_key_id: "${AWS_ACCESS_KEY_ID}"
        secret_access_key: "${AWS_SECRET_ACCESS_KEY}"
        session_token: "${AWS_SESSION_TOKEN:-}"   # optional (temporary creds)
```

**Named profile / SSO**

```yaml
    aws:
      region: us-east-1
      auth:
        profile: "my-sso-profile"   # ~/.aws profile, incl. SSO / credential_process
```

**STS AssumeRole** (cross-account, least-privilege; temporary credentials are
auto-refreshed). Layers on top of the base source — static keys, a profile, or
the default chain when no base source is given:

```yaml
    aws:
      region: us-east-1
      auth:
        assume_role:
          role_arn: "arn:aws:iam::123456789012:role/ferrox"
          session_name: "ferrox"               # optional
          external_id: "${AWS_EXTERNAL_ID:-}"  # optional
          duration_secs: 3600                  # optional
```

### Model IDs and inference profiles

Use the Bedrock model ID as the `model_id` on a routing target. Many newer
models are only invocable through a **cross-region inference profile**, whose ID
is region-prefixed — pass that ID verbatim and Ferrox forwards it as-is:

```yaml
models:
  - alias: claude
    routing:
      strategy: failover
      targets:
        - provider: bedrock-us
          model_id: "eu.anthropic.claude-sonnet-4-5-20250929-v1:0"  # inference profile
        - provider: bedrock-us
          model_id: "amazon.nova-pro-v1:0"                          # on-demand model
```

**Notes**

- `endpoint_url` under `aws` overrides the Bedrock runtime endpoint (VPC
  endpoints / testing); rarely needed.
- Image inputs must be inline base64 `data:` URLs — Converse takes image
  **bytes**, so remote `http(s)` image URLs are skipped (logged as a warning).
- No `api_key` field is used for Bedrock.
- `timeouts` apply as follows: `connect_secs` limits connecting, and `ttfb_secs`
  limits how long a stream may take to start. When it is exceeded, the request is
  retried and fails over. A stream that has started is not cut off. A
  non-streaming request only has an outer bound of an hour plus `ttfb_secs`,
  because Bedrock answers it once the whole response has been generated.
- Errors are classified like every other provider's: a Bedrock service error
  keeps its HTTP status and modeled message (e.g. `429` with
  `ThrottlingException: …`, returned as `provider_error`), so `429`/`5xx` and
  timeouts are retried and fail over, `403` fails over, and other `4xx` are
  returned to the client. A connection that could not be made is a retryable
  `502`, and a `408` from a slow model counts as a timeout. AWS credentials that
  cannot be loaded are not retried but fail over, as a
  [`credential_unavailable`](api-reference.md) `503`. The AWS SDK's own retries
  are disabled: `defaults.retry` is the only retry policy. A request the SDK
  could not build or address (a missing `region`, an invalid `endpoint_url`), and
  an error inside a stream that has already started, are still a `502 aws_error`.

### Prompt caching on Bedrock

Bedrock caching is driven by the same `cache_control` breakpoints as Anthropic —
Ferrox translates them into Converse `cachePoint` blocks, emitted immediately
after the content they terminate. The cache token counters Bedrock returns
(`cacheReadInputTokens` / `cacheWriteInputTokens`) are surfaced on both the
streaming and non-streaming paths, in the same shape as every other provider, so
they flow into metrics, logs and `usage_log` automatically.

Where a breakpoint can go, and how a client sets it:

| Position | Client-facing mechanism | Resulting `cachePoint` |
|---|---|---|
| **Tool definitions** | `cache_control` on a tool definition in `/anthropic/v1/messages` `tools`. OpenAI-format `tools` have no per-tool field, so tools cannot be marked cacheable from `/v1/chat/completions`. | One `cachePoint` at the **end** of `toolConfig.tools` — the whole tool list is cached, whichever tool carried the breakpoint. |
| **System prompt** | `cache_control` on a `system` block (`/anthropic/v1/messages`), or on a `role: "system"` message. | After the system text. |
| **User content** | `cache_control` on a content block. | After that block. |
| **Assistant turn** | A message-level `"cache_control"` on the assistant message (`/v1/chat/completions`). Block-level `cache_control` on assistant content — the only form `/anthropic/v1/messages` has — is not honoured on Bedrock. | After that turn's text and `toolUse` blocks. |

Bedrock-specific constraints:

| Constraint | Behaviour |
|---|---|
| **Max 4 cache points per request** | Counted across all positions above. If more are requested, Ferrox keeps the **last 4** and logs the rest at `debug`. Caching is prefix-based, so a later breakpoint covers everything an earlier one would. The prefix order is tool definitions, then system, then messages, so a tool breakpoint is dropped first, then system breakpoints. |
| **Supported model families** | `cachePoint` is emitted only for Anthropic Claude and Amazon Nova models. Other families reject the block outright, so an unrecognised model deliberately gets no cache points rather than a failed request. |
| **TTL is fixed at 5 minutes** | Refreshed on each cache hit; not configurable. |
| **Minimum cacheable prefix varies by family** | Below the minimum a `cachePoint` is a **silent no-op**, not an error — the request succeeds with no caching. Watch `ferrox_tokens_total{type="cache_write"}` to confirm caching is actually happening. |

A request with no `cache_control` produces a Converse payload identical to
before caching support existed.

---

## Z.AI GLM

```yaml
providers:
  - name: glm-primary
    type: glm
    api_key: "${GLM_API_KEY}"
    base_url: "https://api.z.ai/api/paas/v4"
    # GLM Coding Plan: use https://api.z.ai/api/coding/paas/v4
```

GLM uses an OpenAI-compatible API, so Ferrox routes requests through the same adapter as OpenAI with no transformation. All OpenAI features (streaming, tool use, system prompts) work as-is.

The `base_url` already includes GLM's version prefix (`/v4`); the adapter appends `/chat/completions` to produce the correct endpoint `https://api.z.ai/api/paas/v4/chat/completions`.

Available models: `GLM-5.1`, `GLM-5`, `GLM-4.7`, `GLM-4.5-air`.

**Required env var:** `GLM_API_KEY`

> **Vision on coding-plan endpoints.** Ferrox forwards image parts to every
> provider type, but Z.AI's Anthropic-compatible coding-plan endpoint and the
> Kimi coding plan should not be relied on for vision. Z.AI's Anthropic-compatible
> `https://api.z.ai/api/anthropic` has been measured accepting an image block
> from any model, never decoding it, charging a flat ~150 prompt tokens
> regardless of image size, and returning **HTTP 200 with an invented answer** —
> no error, nothing a gateway can detect. The Kimi coding plan
> (`https://api.kimi.com/coding/v1`) could not be verified directly (it was
> returning errors when tested); treat it as text-only until confirmed. Z.AI's
> OpenAI-compatible
> `https://api.z.ai/api/coding/paas/v4` did serve images to the vision model
> `glm-4.5v`, and rejects image parts sent to non-vision models with an explicit
> error. If an image request comes back with a confident but wrong answer, compare
> `usage.prompt_tokens` with and without the image before suspecting the gateway.

---

## Prompt caching (`cache_control`)

Anthropic-style `cache_control` breakpoints are preserved across **every**
routing path, not just Anthropic-to-Anthropic:

| Path | `cache_control` |
|---|---|
| `/anthropic/v1/messages` → `type: anthropic` | Forwarded verbatim (whole body passes through untouched) |
| `/anthropic/v1/messages` → `type: openai` | Preserved |
| `/v1/chat/completions` → `type: anthropic` | Preserved |
| `/v1/chat/completions` → `type: openai` | Preserved |

Breakpoints are carried on individual content blocks and on messages. A
breakpoint on the **system** prompt is preserved too: the gateway's internal
representation holds the system prompt as a single string, so the breakpoint
travels alongside it and is re-attached as a system block when the request goes
to an Anthropic-format provider.

Requests that set no `cache_control` are forwarded byte-identically to before —
no empty keys are introduced.

> Anthropic-only content blocks that have no OpenAI equivalent (`thinking`,
> `document`, `search_result`) are still dropped when routing to an
> OpenAI-format provider, since the upstream would reject them. The dropped
> block's type is logged at `debug` level.

Cache effectiveness is measurable — see
[Observability](observability.md#prompt-cache-metrics) for the
`ferrox_tokens_total{type="cache_read"}` counter and a cache-hit-rate query.

---

## Using multiple entries of the same provider

Add multiple entries to multiply your rate limit budget or add geographic redundancy:

```yaml
providers:
  - name: anthropic-key-1
    type: anthropic
    api_key: "${ANTHROPIC_KEY_1}"

  - name: anthropic-key-2
    type: anthropic
    api_key: "${ANTHROPIC_KEY_2}"

models:
  - alias: claude-sonnet
    routing:
      strategy: round_robin
      targets:
        - provider: anthropic-key-1
          model_id: claude-sonnet-4-20250514
        - provider: anthropic-key-2
          model_id: claude-sonnet-4-20250514
```

This distributes requests evenly across two API keys, effectively doubling the rate limit.

---

## Per-provider overrides

Any provider can override the global `defaults` for timeouts and circuit breaker settings:

```yaml
providers:
  - name: anthropic-primary
    type: anthropic
    api_key: "${ANTHROPIC_API_KEY}"
    timeouts:
      ttfb_secs: 120    # extended for reasoning models
    circuit_breaker:
      failure_threshold: 3   # trip sooner for primary; let fallback take over
```
