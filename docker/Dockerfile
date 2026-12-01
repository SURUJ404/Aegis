# Unified single-binary Aegis deployment.
#
#   docker build -f docker/Dockerfile -t aegis:latest .
#   docker run -p 8080:8080 -e PORT=8080 aegis:latest
#
# Stage 1 builds the dashboard, stage 2 builds the Rust API server in release
# mode, stage 3 ships only the binary + static assets on a minimal distroless
# base. The image runs in self-contained demo mode on a single port, so it
# fits free-tier PaaS hosts (Render, Koyeb, Fly, ...).

# ---- Stage 1: dashboard -----------------------------------------------------
FROM node:20-alpine AS web
WORKDIR /web
COPY web/package.json web/package-lock.json* ./
RUN npm ci || npm install
COPY web/ ./
RUN npm run build

# ---- Stage 2: api-server ----------------------------------------------------
FROM rust:slim-bookworm AS build
WORKDIR /app
RUN apt-get update \
    && apt-get install -y --no-install-recommends pkg-config ca-certificates \
    && rm -rf /var/lib/apt/lists/*
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates
COPY apps ./apps
# Strip container build paths from panic/debug strings too.
ENV RUSTFLAGS="--remap-path-prefix=/app=."
RUN cargo build --release --bin api-server

# ---- Stage 3: runtime -------------------------------------------------------
FROM gcr.io/distroless/cc-debian12
WORKDIR /app
COPY --from=build /app/target/release/api-server /app/api-server
COPY --from=web /web/dist /app/web/dist
ENV LQ_WEB_DIR=/app/web/dist \
    LQ_DEMO_MODE=true \
    LQ_DISABLE_METRICS_PORT=true \
    PORT=8080
EXPOSE 8080
USER 65532:65532
ENTRYPOINT ["/app/api-server"]
