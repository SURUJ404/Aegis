# Deployment

Render is the production host; `render.yaml` provisions the single-origin
engine, dashboard, Postgres, and Key Value resources. Run one engine replica:
live execution is disabled and the current state machine is process-local.

## Docker

The root `Dockerfile` is the production image used by Render:

```sh
docker build -t aegis:latest .
```

It builds the Vite dashboard and the `trading-engine` release binary in
separate stages, then serves both from Debian slim. Render's `PORT` is used
unless `API_BIND` is explicitly set.

The multi-binary `docker/Dockerfile` is used for local Compose:

```sh
docker build -f docker/Dockerfile -t lq/trading-engine:0.1.0 .
```

Build another workspace binary by passing `--build-arg BIN=<name>` (default
`trading-engine`):

```sh
docker build --build-arg BIN=market-data-service -t lq/market-data-service .
```

Binaries: `trading-engine`, `market-data-service`, `simulate`, `backtest`,
`api-server`.

## docker-compose

`docker/docker-compose.yml` runs the full stack:

- `postgres` (persistence), `redis` (hot state) — set credentials via `.env` (see `.env.example`)
- `trading-engine` with `persistence.enabled = true`
- `dashboard` (nginx serving the Vite dashboard, proxying `/api` to the
  engine) on `:18000`
- `prometheus` scraping `trading-engine:9100`
- `grafana` on `:3000`

```sh
docker compose -f docker/docker-compose.yml up --build
```

Use a config volume (`config/lq.toml`) to override engine settings.

## Render

The root `Dockerfile` builds the Vite dashboard and the Rust `trading-engine`
into one Debian-slim runtime. The Axum listener serves the UI, `/api/v1/*`,
and `/metrics` on Render's injected `PORT`; `/api/v1/health` is the unauthenticated
health check. `render.yaml` sets `autoDeploy: true` and provisions Singapore
Postgres and Key Value resources.

Set `API_TOKEN` as a Render secret. CEX credentials are placeholders only;
live CEX routing is not enabled. Solana live execution and automatic
rebalancing are explicitly set to `false` in the Blueprint. The gated Jupiter
path additionally requires `AEGIS_SOLANA_PRIVATE_KEY`,
`AEGIS_SOLANA_JUPITER_API_KEY`, explicit risk limits, and `mode = "live"` in
the engine config. It has not been validated with a mainnet transaction; do not
enable it with funds. Database and Redis URLs are wired from the managed
resources.

The same environment overrides work locally:

- **Env overrides.** `EngineConfig::from_toml_with_env` lets
  `DATABASE_URL`/`POSTGRES_URL`, `REDIS_URL`, `LQ_PERSISTENCE_ENABLED`,
  `API_BIND`, `PORT`, `METRICS_BIND` and `LQ_LOG_LEVEL` override TOML settings.
  When `API_BIND` is unset, the engine binds `0.0.0.0:$PORT` (default 8080).

## Config injection

- File: `--config /config/lq.toml` (or `LQ_CONFIG` env var).
- Secrets: `.env` via `dotenvy` (e.g. `DATABASE_URL`, Postgres/Redis URLs read
  from `[persistence]`).
- `LQ_CONFIG` optionally points to an EngineConfig TOML file.

## Operations notes

- `persistence.enabled = true` requires Postgres reachable at startup;
  otherwise the engine logs an error and runs without persistence.
- The engine holds no durable state: restarting a replica re-syncs books from
  snapshots. Do not run more than one engine writing to the same paper venue.
- Grafana dashboards should scrape `lq_*` metrics documented in
  `OPERATIONS.md`.
