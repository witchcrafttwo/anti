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

# Cache dependency compilation using dummy entrypoints for all binaries
COPY Cargo.toml Cargo.lock* ./
RUN mkdir -p src/arb src/morpho && \
    echo "fn main() { println!(\"placeholder\"); }" > src/main.rs && \
    echo "fn main() { println!(\"placeholder\"); }" > src/arb/main.rs && \
    echo "fn main() { println!(\"placeholder\"); }" > src/morpho/main.rs && \
    cargo build --release --bins && \
    rm -rf src

# Copy actual source code and build all release binaries
COPY src ./src
RUN touch src/main.rs src/arb/main.rs src/morpho/main.rs && cargo build --release --bins

# ==============================================================================
# Stage 2: Minimal runtime image
# ==============================================================================
FROM debian:bookworm-slim AS runtime

WORKDIR /app

RUN apt-get update && apt-get install -y --no-install-recommends \
    ca-certificates \
    libssl3 \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /app/data \
    && chmod 0777 /app/data

COPY --from=builder /app/target/release/aave-liq-bot /usr/local/bin/aave-liq-bot
COPY --from=builder /app/target/release/dex-arb-bot /usr/local/bin/dex-arb-bot
COPY --from=builder /app/target/release/morpho-liq-bot /usr/local/bin/morpho-liq-bot

EXPOSE 18080

ENTRYPOINT ["aave-liq-bot"]
