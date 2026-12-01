# # Multi-stage build for any lq binary.
# #   docker build -f docker/Dockerfile -t lq/trading-engine:0.1.0 .
# #   docker build --build-arg BIN=market-data-service -t lq/market-data-service .
# # BIN is the PACKAGE name (trading-engine | market-data-service | backtest-runner |
# # simulator | api-server). The runtime image contains that binary as /app.

# FROM rust:1.88-slim AS builder
# ARG BIN=trading-engine
# WORKDIR /src
# COPY . .
# RUN cargo build --release -p $BIN \
#     && case "$BIN" in \
#          simulator) EXE=simulate ;; \
#          backtest-runner) EXE=backtest ;; \
#          *) EXE=$BIN ;; \
#        esac \
#     && mkdir -p /out \
#     && cp target/release/$EXE /out/app

# FROM debian:bookworm-slim AS runtime
# RUN apt-get update && apt-get install -y --no-install-recommends ca-certificates \
#     && rm -rf /var/lib/apt/lists/*
# COPY --from=builder /out/app /usr/local/bin/app
# COPY docker/config/lq.toml /config/lq.toml
# ENV LQ_CONFIG=/config/lq.toml
# EXPOSE 8080 9100
# CMD ["/usr/local/bin/app"]


# Stage 1: Plan dependencies
FROM lukemathwalker/cargo-chef:latest-rust-1.83-slim-bookworm AS chef
WORKDIR /app

FROM chef AS planner
COPY . .
RUN cargo chef prepare --recipe-path recipe.json

# Stage 2: Build dependencies & workspace binary
FROM chef AS builder
RUN apt-get update && apt-get install -y pkg-config libssl-dev && rm -rf /var/lib/apt/lists/*
COPY --from=planner /app/recipe.json recipe.json
RUN cargo chef cook --release --recipe-path recipe.json

COPY . .
# Build only the unified api-server binary (with embedded simulation/engine support)
RUN cargo build --release --bin api-server

# Stage 3: Minimal distroless runtime (~25MB total image)
FROM gcr.io/distroless/cc-debian12
WORKDIR /app
COPY --from=builder /app/target/release/api-server /app/api-server

ENV RUST_LOG=info
ENV PORT=8080
EXPOSE 8080

ENTRYPOINT ["/app/api-server"]