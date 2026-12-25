# ── Stage 1: Build ─────────────────────────────────────────────────────────────
FROM rust:1.100.1-slim-bookworm@sha256:e7e97f5b70b6b2ddad4aa07a235d2cf56863618ea254483aebf9e93fbac6f3bc AS builder

# protobuf-compiler required by opentelemetry-otlp/tonic build script
# git required by build.rs (git rev-parse for version embedding)
RUN apt-get update && apt-get install -y --no-install-recommends \
    protobuf-compiler \
    git \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /build

# Cache dependency compilation layer — copy workspace manifests + build script first, stub src.
# build.rs runs here too; GIT_SHA will be "unknown" for the dep-cache layer, which is fine.
COPY Cargo.toml Cargo.lock ./
COPY ferrox/Cargo.toml ferrox/Cargo.toml
COPY ferrox/build.rs ferrox/build.rs
COPY ferrox-cp/Cargo.toml ferrox-cp/Cargo.toml
COPY ferrox-budget/Cargo.toml ferrox-budget/Cargo.toml
COPY ferrox-jwks/Cargo.toml ferrox-jwks/Cargo.toml
COPY ferrox-providers/Cargo.toml ferrox-providers/Cargo.toml
RUN mkdir -p ferrox/src ferrox-cp/src ferrox-budget/src ferrox-jwks/src ferrox-providers/src \
    && echo 'fn main() {}' > ferrox/src/main.rs \
    && echo 'fn main() {}' > ferrox-cp/src/main.rs \
    && : > ferrox-budget/src/lib.rs \
    && : > ferrox-jwks/src/lib.rs \
    && : > ferrox-providers/src/lib.rs \
    && cargo build --locked --release -p ferrox \
    && rm -rf ferrox/src ferrox-cp/src ferrox-budget/src ferrox-jwks/src ferrox-providers/src

# Copy real source and rebuild only ferrox (deps already cached above)
COPY ferrox-budget/src ./ferrox-budget/src
COPY ferrox-jwks/src ./ferrox-jwks/src
COPY ferrox-providers/src ./ferrox-providers/src
COPY ferrox/src ./ferrox/src
RUN touch ferrox/src/main.rs ferrox-budget/src/lib.rs ferrox-jwks/src/lib.rs ferrox-providers/src/lib.rs \
    && cargo build --locked --release -p ferrox

# ── Stage 2: Runtime ──────────────────────────────────────────────────────────
FROM debian:bookworm-slim@sha256:e67eeead736ff7bbe258ef088bff683635c561b1fcfefad0806c1df4ab49ce0e

# Runtime deps + non-root user
RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    wget \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd -r ferrox && useradd -r -g ferrox ferrox

WORKDIR /app

COPY --from=builder /build/target/release/ferrox ./ferrox
COPY ferrox/config/config.yaml ./config/config.yaml

USER ferrox

EXPOSE 8080

HEALTHCHECK --interval=10s --timeout=3s --start-period=15s --retries=3 \
    CMD wget -qO- http://localhost:8080/healthz || exit 1

ENTRYPOINT ["./ferrox"]
