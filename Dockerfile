# Unified Aegis deployment. The trading engine serves both the dashboard and
# control-plane API from one listener.

# ---- Stage 1: frontend ------------------------------------------------------
FROM node:20-bookworm-slim AS web
WORKDIR /app/web
COPY web/package.json web/package-lock.json ./
RUN npm ci
COPY web/ ./
RUN npm run build

# ---- Stage 2: Rust engine ---------------------------------------------------
FROM rust:1-bookworm AS build
WORKDIR /app
RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY apps ./apps
ENV RUSTFLAGS="--remap-path-prefix=/app=."
RUN cargo build --release --bin trading-engine

# ---- Stage 3: runtime -------------------------------------------------------
FROM debian:bookworm-slim AS runtime
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates libssl3 \
    && rm -rf /var/lib/apt/lists/* \
    && mkdir -p /app/web/dist /var/lib/aegis \
    && chown -R 65532:65532 /app /var/lib/aegis
WORKDIR /app
COPY --from=build --chown=65532:65532 /app/target/release/trading-engine /usr/local/bin/trading-engine
COPY --from=web --chown=65532:65532 /app/web/dist /app/web/dist
ENV LQ_WEB_DIR=/app/web/dist \
    LQ_DATA_DIR=/var/lib/aegis \
    LQ_DISABLE_METRICS_PORT=true \
    PORT=8080
EXPOSE 8080
USER 65532:65532
ENTRYPOINT ["/usr/local/bin/trading-engine"]
