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

# Cache dependency compilation using a dummy main.rs
COPY Cargo.toml Cargo.lock* ./
RUN mkdir -p src && \
    echo "fn main() { println!(\"placeholder\"); }" > src/main.rs && \
    cargo build --release && \
    rm -rf src

# Copy actual source code and build the final release binary
COPY src ./src
RUN touch src/main.rs && cargo build --release --bin aave-liq-bot

# ==============================================================================
# Stage 2: Minimal runtime image
# ==============================================================================
FROM debian:bookworm-slim AS runtime

WORKDIR /app

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    libssl3 \
    && rm -rf /var/lib/apt/lists/* \
    && useradd --create-home --shell /bin/bash botuser \
    && mkdir -p /app/data \
    && chown -R botuser:botuser /app

COPY --from=builder /app/target/release/aave-liq-bot /usr/local/bin/aave-liq-bot

USER botuser

ENTRYPOINT ["aave-liq-bot"]
