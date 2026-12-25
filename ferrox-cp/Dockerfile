# ── Stage 1: Build UI ─────────────────────────────────────────────────────────
FROM node:22-slim AS ui-builder

WORKDIR /build/ferrox-cp/ui

# Cache npm deps layer
COPY ferrox-cp/ui/package.json ferrox-cp/ui/package-lock.json ./
RUN npm ci --ignore-scripts

# Build the SPA
COPY ferrox-cp/ui .
RUN npm run build

# ── Stage 2: Build Rust ────────────────────────────────────────────────────────
FROM rust:1.100.1-slim-bookworm@sha256:e7e97f5b70b6b2ddad4aa07a235d2cf56863618ea254483aebf9e93fbac6f3bc AS builder

# git required for workspace metadata; no protobuf needed by ferrox-cp
RUN apt-get update && apt-get install -y --no-install-recommends \
    git \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build

# Cache dependency compilation layer — copy workspace manifests first, stub src.
# The stub build does NOT include include_dir! so ui/dist need not exist yet.
COPY Cargo.toml Cargo.lock ./
COPY ferrox/Cargo.toml ferrox/Cargo.toml
COPY ferrox/build.rs ferrox/build.rs
COPY ferrox-cp/Cargo.toml ferrox-cp/Cargo.toml
# ferrox-cp does not depend on ferrox-providers, but ferrox does — by path — so
# cargo has to be able to resolve its manifest AND its targets to load the
# workspace at all. The stub lib.rs therefore stays for the whole build; it is
# never compiled, since only -p ferrox-cp is ever built here.
COPY ferrox-providers/Cargo.toml ferrox-providers/Cargo.toml
COPY ferrox-budget/Cargo.toml ferrox-budget/Cargo.toml
COPY ferrox-jwks/Cargo.toml ferrox-jwks/Cargo.toml
RUN mkdir -p ferrox/src ferrox-cp/src ferrox-budget/src ferrox-jwks/src ferrox-providers/src \
    && echo 'fn main() {}' > ferrox/src/main.rs \
    && echo 'fn main() {}' > ferrox-cp/src/main.rs \
    && : > ferrox-budget/src/lib.rs \
    && : > ferrox-jwks/src/lib.rs \
    && : > ferrox-providers/src/lib.rs \
    && cargo build --locked --release -p ferrox-cp \
    && rm -rf ferrox/src ferrox-cp/src ferrox-budget/src ferrox-jwks/src

# Copy the built UI so include_dir! can embed it
COPY --from=ui-builder /build/ferrox-cp/ui/dist ./ferrox-cp/ui/dist

# Copy real source and rebuild only ferrox-cp (deps already cached above)
COPY ferrox-budget/src ./ferrox-budget/src
COPY ferrox-jwks/src ./ferrox-jwks/src
COPY ferrox-cp/src ./ferrox-cp/src
COPY ferrox-cp/migrations ./ferrox-cp/migrations
RUN touch ferrox-cp/src/main.rs ferrox-budget/src/lib.rs ferrox-jwks/src/lib.rs \
    && cargo build --locked --release -p ferrox-cp

# ── Stage 3: Runtime ──────────────────────────────────────────────────────────
FROM debian:bookworm-slim

# Runtime deps + non-root user
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    wget \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd -r ferrox && useradd -r -g ferrox ferrox

WORKDIR /app

COPY --from=builder /build/target/release/ferrox-cp ./ferrox-cp

USER ferrox

EXPOSE 9090

HEALTHCHECK --interval=10s --timeout=3s --start-period=15s --retries=3 \
    CMD wget -qO- http://localhost:9090/healthz || exit 1

ENTRYPOINT ["./ferrox-cp"]
