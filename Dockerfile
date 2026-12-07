# syntax=docker/dockerfile:1

# ==============================================================================
# Stage 1: Dependency caching & Release build
# ==============================================================================
FROM rust:1-slim-bookworm AS builder

WORKDIR /app

# Install build essentials required for native crates (TLS / C bindings if any)
RUN apt-get update && apt-get install -y --no-install-recommends \
    pkg-config \
    libssl-dev \
    ca-certificates \
    && rm -rf /var/lib/apt/lists/*

# Copy manifests and source, reusing BuildKit caches across rebuilds
COPY Cargo.toml Cargo.lock ./
COPY src ./src

RUN --mount=type=cache,id=defi-bot-cargo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=defi-bot-cargo-git,target=/usr/local/cargo/git \
    --mount=type=cache,id=defi-bot-target,target=/app/target \
    cargo build --release --locked --bins && \
    mkdir -p /out && \
    cp /app/target/release/dashboard-hub /app/target/release/lp-bot /app/target/release/trade-bot /app/target/release/hl-bot /out/

# ==============================================================================
# Stage 2: Minimal runtime image
# ==============================================================================
FROM debian:bookworm-slim AS runtime

WORKDIR /app

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    libssl3 \
    curl \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /app/data \
    && chmod 0777 /app/data

COPY --from=builder /out/dashboard-hub /usr/local/bin/dashboard-hub
COPY --from=builder /out/lp-bot /usr/local/bin/lp-bot
COPY --from=builder /out/trade-bot /usr/local/bin/trade-bot
COPY --from=builder /out/hl-bot /usr/local/bin/hl-bot

EXPOSE 18080

HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
    CMD curl -fsS http://127.0.0.1:18080/healthz || exit 1

ENTRYPOINT ["dashboard-hub"]
