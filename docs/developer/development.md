# Development

## Prerequisites

- Rust 1.74+ (`rustup update stable`)
- `protobuf-compiler` (for opentelemetry-otlp/tonic build)
  - Ubuntu/Debian: `sudo apt install protobuf-compiler`
  - macOS: `brew install protobuf`
- Node.js 18+ and npm (for the ferrox-cp admin UI)
  - Ubuntu/Debian: `sudo apt install nodejs npm` or use [nvm](https://github.com/nvm-sh/nvm)
  - macOS: `brew install node`
- Docker (for the tests that need PostgreSQL or Redis, and for the integration stack)
- `pre-commit` (strongly recommended)
  - `pip install pre-commit` or `brew install pre-commit`

## Pre-commit hooks

Install hooks once after cloning:

```bash
pre-commit install
```

On every commit and merge, this runs `cargo fmt`, `cargo clippy -- -D warnings`, the config schema check and the whole test suite (`scripts/test.sh`), catching issues before they reach CI. A failure in any of them stops the commit. If you installed the hooks before the tests were added, run the command again to cover merges too.

Some tests need PostgreSQL or Redis. The script starts temporary ones in Docker, or uses the servers in `DATABASE_URL` and `TEST_REDIS_URL` if those are set. CI also runs the Redis tests on Redis 4. All contributors are expected to have the hooks installed.

## Common tasks (Makefile)

```bash
make build              # debug build (all workspace members)
make build-release      # release build (all workspace members)
make test               # run all tests (all workspace members)
make fmt                # format code
make lint               # clippy
make check              # fmt-check + lint + test (CI equivalent)

make run-ferrox         # run gateway locally (loads .env, uses ferrox/config/local.yaml)
make run-ferrox-cp      # run control plane locally (loads .env, builds UI, requires PostgreSQL)

make docker-up          # start full stack with Docker Compose
make ui-install         # npm ci for the ferrox-cp admin UI
make ui-build           # build the admin UI (outputs to ferrox-cp/ui/dist/)
make ui-dev             # start Vite dev server proxying to localhost:9090
make help               # list all targets
```

> **Admin UI and `cargo build`:** `ferrox-cp/ui/dist/index.html` is a committed placeholder
> so `cargo build -p ferrox-cp` always succeeds even without a prior UI build.  Run
> `make ui-build` once (or whenever you change UI source) to embed the real UI.

## Build

```bash
# Build all workspace members
cargo build --workspace
cargo build --release --workspace

# Build a specific package
cargo build -p ferrox
cargo build -p ferrox-cp
```

## Run tests

### Gateway tests (no database required)

```bash
cargo test -p ferrox

# Specific module
cargo test -p ferrox config::tests

# Show stdout
cargo test -p ferrox -- --nocapture
```

### Redis rate limiter tests (requires Redis)

These are ignored by default:

```bash
docker run --name ferrox-test-redis -p 6379:6379 -d redis:7-alpine

TEST_REDIS_URL="redis://localhost:6379" \
  cargo test -p ferrox redis_backend -- --ignored
```

### Usage writer test (requires PostgreSQL)

Also ignored by default. It uses the control plane's migrations, and `DATABASE_URL` as in the next section:

```bash
DATABASE_URL="postgres://postgres:testpass@localhost:5433/postgres" \
  cargo test -p ferrox usage_writer -- --ignored
```

### Control-plane tests (requires PostgreSQL)

The `ferrox-cp` integration tests use `#[sqlx::test]` which spins up isolated temporary databases. You need a running Postgres instance:

```bash
# Start a local Postgres container (first time only)
docker run --name ferrox-test-pg \
  -e POSTGRES_PASSWORD=testpass \
  -p 5433:5432 \
  -d postgres:16-alpine

# Run ferrox-cp tests
DATABASE_URL="postgres://postgres:testpass@localhost:5433/postgres" \
  cargo test -p ferrox-cp -- --test-threads=1

# Or export the variable for the session
export DATABASE_URL="postgres://postgres:testpass@localhost:5433/postgres"
cargo test -p ferrox-cp -- --test-threads=1
```

> **Why `--test-threads=1`?** `#[sqlx::test]` creates a temporary database per test. The `config::tests` module mutates `DATABASE_URL` via environment variables; serialising all tests prevents races between those env-var writes and the DB integration tests.

### All workspace tests

```bash
# Set DATABASE_URL first (see above), then:
cargo test --workspace -- --test-threads=1
```

## Run locally

### First-time setup

```bash
# Generate .env from the example (auto-fills CP_ENCRYPTION_KEY and CP_ADMIN_KEY)
make setup

# Edit .env and set at least one provider API key, e.g.:
# ANTHROPIC_API_KEY=sk-ant-...
```

`make setup` is idempotent — safe to re-run, it skips if `.env` already exists.

### Gateway only (quickest start)

The gateway runs standalone — no database or control plane needed. It only requires at least one provider API key in `.env`.

```bash
make run-ferrox
```

This automatically:
1. Creates `ferrox/config/local.yaml` from the minimal template (first run only)
2. Loads `.env`
3. Runs `cargo run -p ferrox`

The gateway listens on `http://localhost:8080` by default. To change the port, set `FERROX_PORT=<n>` in `.env`.

### Control plane (ferrox-cp)

The control plane requires PostgreSQL and the secrets generated by `make setup`.

```bash
# 1. Start a local Postgres instance
docker run --name ferrox-cp-pg \
  -e POSTGRES_DB=ferrox_cp \
  -e POSTGRES_USER=ferrox \
  -e POSTGRES_PASSWORD=ferrox \
  -p 5432:5432 \
  -d postgres:16-alpine

# 2. Make sure DATABASE_URL in .env points to it (the default matches the command above):
#    DATABASE_URL=postgres://ferrox:ferrox@localhost:5432/ferrox_cp

# 3. Run (builds UI then starts the binary)
make run-ferrox-cp
```

`make run-ferrox-cp` builds the admin UI (`npm run build`) and then starts the binary with `.env` loaded. On first run this takes ~30 s for the npm build; subsequent runs are fast because `ui-build` depends on `ui-install` which only re-runs if needed.

Required `.env` variables (auto-generated by `make setup`):

| Variable | Description |
|---|---|
| `DATABASE_URL` | PostgreSQL connection string |
| `CP_ENCRYPTION_KEY` | 64 hex chars — AES-256-GCM key for private keys at rest |
| `CP_ADMIN_KEY` | Bearer token for the admin REST API and UI |
| `CP_ISSUER` | JWT `iss` claim — must match gateway `trusted_issuers` (default: `http://localhost:9090`) |
| `CP_PORT` | Listen port (default: `9090`) |

On startup the control plane runs database migrations automatically, generates an RSA-2048 signing key if none exist, and starts background tasks (key retirement, budget enforcement).

**Admin UI:** Open `http://localhost:9090` and log in with `CP_ADMIN_KEY`.

### Gateway + control plane together

Run each in a separate terminal. Both load from `.env`.

```bash
# Terminal 1 — control plane (start this first; gateway waits for it in Docker, but locally order doesn't matter)
make run-ferrox-cp

# Terminal 2 — gateway
make run-ferrox
```

To enable JWT-based auth and usage tracking, uncomment these sections in `ferrox/config/local.yaml`:

```yaml
trusted_issuers:
  - issuer: "http://localhost:9090"
    jwks_uri: "http://localhost:9090/.well-known/jwks.json"
    trust_claims: true

usage_database_url: "postgres://ferrox:ferrox@localhost:5432/ferrox_cp"
```

Create a client and obtain a JWT:

```bash
# Create an API client
curl -s -X POST http://localhost:9090/api/clients \
  -H "Authorization: Bearer $CP_ADMIN_KEY" \
  -H "Content-Type: application/json" \
  -d '{"name":"my-app","allowed_models":["*"],"rpm":100,"burst":10,"token_ttl_seconds":900}' \
  | jq .

# Exchange the API key for a JWT (use the api_key from the response above)
curl -s -X POST http://localhost:9090/token \
  -H "Authorization: Bearer sk-cp-<key-from-above>" \
  | jq .

# Use the JWT with the gateway
curl http://localhost:8080/v1/models \
  -H "Authorization: Bearer <jwt-from-above>"
```

### Full stack (Docker Compose)

Runs everything together — gateway, control plane, PostgreSQL, and the LGTM observability stack (Grafana, Loki, Tempo, Mimir, OTEL Collector).

```bash
make docker-up
```

Default service URLs:

| Service | URL | Notes |
|---|---|---|
| Gateway | `http://localhost:8080` | Override port with `FERROX_PORT` in `.env` |
| Control plane | `http://localhost:9090` | Override port with `CP_PORT` in `.env` |
| Grafana | `http://localhost:3000` | Login: `admin` / `admin` |
| OTLP gRPC | `localhost:4317` | |
| OTLP HTTP | `localhost:4318` | |

**Port overrides:** Set `FERROX_PORT=<n>` and/or `CP_PORT=<n>` in `.env` before running `make docker-up`. The compose file updates both the host port mapping and the in-container bind port automatically.

**Reaching host services from containers:** Both the `ferrox` and `ferrox-cp` containers can reach services running on your host machine via `http://host.docker.internal:<port>/...`. This works on Linux (Docker 20.10+), macOS, and Windows Docker Desktop. Use this when configuring webhook event endpoints that point to a local service, e.g.:

```bash
# .env
BILLING_WEBHOOK_URL=http://host.docker.internal:3001/webhook
```

**Startup order:** The gateway waits for `ferrox-cp` to be healthy before starting. Ensure `CP_ENCRYPTION_KEY` and `CP_ADMIN_KEY` are set in `.env` — if the control plane fails its health check, the gateway will not start.

## Project structure

This is a Cargo workspace. The root `Cargo.toml` is the workspace manifest.

```
Cargo.toml          workspace manifest (members: ferrox, ferrox-cp)
Cargo.lock          shared workspace lock file

ferrox/             gateway binary crate
  Cargo.toml
  build.rs          version embedding (git SHA at compile time)
  src/
    main.rs           entry point
    server.rs         HTTP router construction
    config.rs         config loading and validation
    state.rs          shared application state
    auth.rs           auth middleware + budget reservation
    router.rs         model alias resolution
    error.rs          error types and HTTP responses
    types.rs          OpenAI wire types
    retry.rs          retry logic with backoff
    metrics.rs        startup metrics shim
    usage_writer.rs   async batched writer (mpsc → PostgreSQL usage_log)
    budget_enforcer.rs  Redis-backed budget check + reconciliation (Lua scripts)
    event_dispatcher.rs async webhook dispatcher (mpsc → HTTP POST with retry)

    providers/        one file per provider
    lb/               load balancing and circuit breakers
    ratelimit/        token bucket rate limiter
    telemetry/        logging, metrics, tracing
    handlers/         HTTP request handlers

  config/
    config.yaml           example configuration
    config_minimal.yaml   quickstart template
  config.schema.json      JSON Schema for config validation

ferrox-cp/          control plane binary crate
  Cargo.toml
  Dockerfile        multi-stage: node:22-slim UI build → rust builder → debian slim
  migrations/
    20240001000000_initial_schema.sql
    20240002000000_usage_log.sql
    20240003000000_client_budgets.sql
  src/
    main.rs           entry point, MIGRATOR static, startup key seeding, background tasks
    budget.rs         periodic budget checker (revokes over-budget clients)
    config.rs         CpConfig loaded from env vars
    error.rs          CpError (top-level error enum)
    state.rs          CpState (db pool + config)
    ui.rs             SPA handler: embeds ui/dist via include_dir!, serves static
                      files by MIME type, falls back to index.html for SPA routes
    crypto/
      mod.rs
      keys.rs         RSA-2048 keypair generation (PKCS#1 DER output)
      encrypt.rs      AES-256-GCM encrypt/decrypt for private keys at rest
      jwks.rs         DER public key → JWK (RFC 7517)
      jwt.rs          JwtSigner — sign JWTs (includes budget claims)
    handlers/
      mod.rs
      health.rs       GET /healthz
      jwks.rs         GET /.well-known/jwks.json
      token.rs        POST /token — API key → JWT exchange
      admin/
        mod.rs
        clients.rs    CRUD + revoke + usage + budget + reactivate
        signing_keys.rs  list + rotate signing keys
        audit.rs      filterable audit log
    middleware/
      admin_auth.rs   Bearer token check (subtle::ConstantTimeEq)
    db/
      mod.rs
      models.rs       Client, SigningKey, AuditEntry, AuditEvent, UsageRecord, UsageSummary
      error.rs        RepoError
      client_repo.rs  CRUD + budget + reactivate + find_over_budget
      signing_key_repo.rs
      audit_repo.rs
      usage_repo.rs   batch insert + summarize + paginated list
  ui/               React + TypeScript admin SPA
    package.json
    vite.config.ts  proxies /api → localhost:9090 in dev mode
    tailwind.config.ts
    index.html      entry point (production HTML is generated by Vite build)
    dist/
      index.html    placeholder committed to repo; real assets built by CI/Docker
    src/
      main.tsx      QueryClient + BrowserRouter setup
      App.tsx       route definitions, auth gate
      api.ts        typed fetch wrapper, admin key storage
      index.css     Tailwind base styles
      pages/
        Login.tsx         admin key entry (validates before persisting)
        Dashboard.tsx     overview stats + recent audit events
        Clients.tsx       client table, create modal, revoke confirm
        ClientDetail.tsx  usage chart (Recharts), per-client audit log
        SigningKeys.tsx    key table with active/retiring/retired badges
        AuditLog.tsx      filterable audit table with expandable metadata
      components/
        Layout.tsx        sidebar nav + sign-out
        ui/               minimal Tailwind component library
          Button.tsx
          Badge.tsx
          Card.tsx
          Dialog.tsx
          Input.tsx
          Label.tsx

docs/
  user/             user-facing guides
  developer/        this directory
```

## Adding a new provider

1. Create `ferrox/src/providers/yourprovider.rs`
2. Implement the `ProviderAdapter` trait:

```rust
#[async_trait]
impl ProviderAdapter for YourAdapter {
    fn name(&self) -> &str { "your-provider" }

    async fn chat(
        &self,
        req: &ChatCompletionRequest,
        model_id: &str,
    ) -> Result<ChatCompletionResponse, ProxyError> {
        // transform request, call API, transform response
    }

    async fn chat_stream(
        &self,
        req: &ChatCompletionRequest,
        model_id: &str,
    ) -> Result<ProviderStream, ProxyError> {
        // transform request, call streaming API, return SSE stream
    }
}
```

3. Add a new variant to `ProviderType` in `ferrox/src/config.rs`
4. Register the adapter in `ferrox/src/providers/mod.rs` inside `build_registry()`
5. Add a test covering at least the request transformation

## Adding a new routing strategy

1. Add a variant to `LbStrategy` in `ferrox/src/lb/strategy.rs`
2. Implement the `select(&[bool]) -> Option<usize>` match arm
3. Add a corresponding variant to `RoutingStrategy` in `ferrox/src/config.rs`
4. Wire it in `ferrox/src/lb/mod.rs` inside `RoutePool::from_config()`
5. Add unit tests

## Testing guidelines

- Unit tests live in `#[cfg(test)] mod tests` at the bottom of each source file.
- Use `AtomicU32` counters to verify call counts in retry tests.
- Use `initial_backoff_ms: 0` in retry configs to prevent actual sleeps in tests.
- Prometheus metrics use `once_cell::sync::Lazy` to avoid duplicate registration panics across tests.
- Do not mock the provider HTTP layer in unit tests; test logic and transformation functions directly.

## Code style

- `cargo fmt` before committing
- `cargo clippy -- -D warnings` must pass
- No `unwrap()` in non-test code except inside `Lazy::new(|| ...)` metric registrations (panics there indicate a programming error, not a runtime error)
- Prefer `Arc<T>` over `Rc<T>` everywhere (we are multi-threaded)
- Log with structured fields using `tracing::info!(field = %value, "message")`

## CI checks

The CI pipeline runs:

1. `cargo fmt --all --check`
2. `cargo clippy --workspace -- -D warnings`
3. `cargo test --workspace -- --test-threads=1` (with a Postgres 16 service container)
4. `cargo build --release --workspace`
5. `cd ferrox-cp/ui && npm ci && npm run build` (TypeScript type-check + Vite build)
6. Config schema validation (`check-jsonschema`)
7. `cargo audit` (security advisories)
8. Docker image build for `ferrox-cp` (push to GHCR on merge to `main`)
9. Provider crate boundary — asserts the lean `ferrox-providers` build pulls in
   no `axum`, `utoipa` or `aws-*`, and that every git ref the crate's docs tell
   consumers to pin actually resolves in this repo

## Releasing `ferrox-providers`

The library is versioned **independently of the gateway** and is not published to
crates.io, so consumers depend on it by git ref. To cut a new reference point:

1. Bump `version` in `ferrox-providers/Cargo.toml` and merge that — the tag name
   must match the version the crate declares, or a consumer pinning
   `providers-v0.2.0` gets a crate calling itself `0.1.0`.
2. Tag the merged commit, with a plain annotated tag:

```bash
git tag -a providers-v0.2.0 <sha> -m "ferrox-providers 0.2.0 — <what changed>"
git push origin providers-v0.2.0
```

Then update the pin in `ferrox-providers/README.md` and the crate docs in
`ferrox-providers/src/lib.rs` — the `Provider crate boundary` job fails if they
name a ref that does not exist, which is what let `providers-v0.1.0` be
documented for months before it was created (#150).

**Do not publish a `providers-*` tag as a GitHub Release.** `release.yml` triggers
on `release: [published]`, so doing so would run the gateway's binary, GHCR and
Homebrew pipeline against a non-semver tag. Pushing the bare tag does not trigger
anything.
