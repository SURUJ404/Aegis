# Orbit Flare

A multi-venue crypto liquidity engine written in Rust. Orbit Flare is a local order book, market data pipeline, strategy engine, risk gate, and execution layer designed for deterministic backtesting and paper trading. A gated Jupiter SOL/USDC live execution path is available but remains disabled by default and has not been validated with a mainnet transaction.

<p align="center">
  <a href="https://youtu.be/d5GNK2ZURvE">
    <img src="https://img.youtube.com/vi/d5GNK2ZURvE/maxresdefault.jpg" alt="Orbit Flare Demo" width="900">
  </a>
</p>


## Problem

Market making across centralized and decentralized venues requires:
- Normalizing heterogeneous market data streams (CEX WebSocket, on-chain gRPC) into a single event model
- Maintaining a consistent local order book with gap detection
- Inserting a risk gate between strategy decisions and order placement
- Running the full pipeline deterministically so backtests are reproducible

Orbit Flare addresses this with a pipeline architecture where each stage is a separate crate, all inter-component communication flows through typed bounded event buses, and the backtest runner replays identical inputs to byte-identical outputs.

## Shipping phase: Beta

Orbit Flare is shipping as a beta for evaluation through paper trading and
backtesting. The limited Jupiter live path is opt-in and not mainnet-verified.

Features marked **[IMPLEMENTED]** are working and tested. Features marked **[PLANNED]** are designed but not yet built.

| Area | Status |
|---|---|
| Order book (BTreeMap tick-based, sequence management, gap detection) | **[IMPLEMENTED]** |
| Market data adapters (OKX, Binance, Bybit WebSocket) | **[IMPLEMENTED]** |
| Solana market data adapter (Raydium AMM/CLMM/Cpmm, OpenBook, Jupiter, Pump.fun) | **[IMPLEMENTED]** |
| Yellowstone Solana processed transaction monitor (monitor-only) | **[IMPLEMENTED]** |
| Solana execution primitives (intents, transaction helpers, reconciliation) | **[IMPLEMENTED]** |
| Strategy trait and baseline market-making strategy | **[IMPLEMENTED]** |
| Risk engine (limits, kill switch, trip-wires) | **[IMPLEMENTED]** |
| Paper execution venue with fill model | **[IMPLEMENTED]** |
| Deterministic backtest runner | **[IMPLEMENTED]** |
| Synthetic market data generator | **[IMPLEMENTED]** |
| Event bus (bounded, typed, DropNewest/Block policies) | **[IMPLEMENTED]** |
| Control-plane API (Axum, auth, start/stop/kill) | **[IMPLEMENTED]** |
| Authenticated manual Jupiter SOL/USDC quote-and-confirm UI/API | **[IMPLEMENTED]** (live-gated; mainnet transaction not verified) |
| Persistence (Postgres, Redis hot state) | **[IMPLEMENTED]** |
| Telemetry (tracing, Prometheus metrics, latency histograms) | **[IMPLEMENTED]** |
| Web dashboard (React/Vite) | **[IMPLEMENTED]** |
| Docker / docker-compose / Render Blueprint | **[IMPLEMENTED]** |
| Event-sourced sequencer (`lq-sequencer`: WAL, snapshot, replay, state hash) | **[IMPLEMENTED]** |
| Central limit order book (`lq-clob`: price-time match, TIF, STP, cancel/replace, ST expiry) | **[IMPLEMENTED]** |
| Perpetuals margin & liquidation (`lq-perps`) | **[IMPLEMENTED]** |
| Multi-venue oracle with circuit breakers (`lq-oracle`) | **[IMPLEMENTED]** |
| Signing primitives (Ed25519 and HMAC-SHA256) | **[IMPLEMENTED]** |
| Signed-order gateway (client Ed25519 ingress, rate/nonce/replay limits, WS) | **[IMPLEMENTED]** |
| Durable event stream + indexer (Kafka/Redpanda, REST/WS reads, lag metrics) | **[IMPLEMENTED]** (real-broker integration tests pending) |
| Raft replication (3-node openraft, failover, hash divergence) | **[IMPLEMENTED]** |
| External market-making client (`lq-mm-client`, signed Gateway ingress) | **[IMPLEMENTED]** (paper-only; decision-level backtest parity) |
| Live CEX trading mode | **[PLANNED]** |
| Solana Jupiter V2 SOL/USDC inventory rebalancer | **[IMPLEMENTED]** (explicit opt-in; mainnet transaction not verified) |
| Manual Jupiter SOL/USDC quote-and-confirm swaps | **[IMPLEMENTED]** (separately gated; mainnet transaction not verified) |
| Solana Raydium live order execution | **[PLANNED]** |

### Delivery stage status

In the project roadmap, the signed-order Gateway is Stage 5; Stage 6 is the
indexer and event stream.

| Stage | Scope | Status |
|---|---|---|
| 1-4 | Sequencer, CLOB, perps, and oracle | **Complete** |
| 5 | Signed-order Gateway | **Complete (paper-only)** - Ed25519 client envelopes, edge validation/rate limits, REST + WS ingress, separate operator auth, sequencer admission |
| 6 | Indexer and event stream | **Implemented; real-broker tests pending** - post-commit events to Kafka/Redpanda, checkpointed projection, REST/WS read API, dashboard lag chip; Docker was unavailable here so the env-gated Kafka/Postgres tests have not run green |
| 7 | Raft replication | **Complete locally (paper-only)** - `lq-consensus` on openraft 0.9.26 with three `raft-node` processes: durable log/state, quorum commits, follower replication, leader failover, restart recovery, hash comparison and fail-closed divergence. The gateway is not yet wired to the cluster |
| 8 | Strategy as an external client | **Complete (paper-only)** - `lq-mm-client` + `mm-client` submit Ed25519-signed quotes through the authenticated Gateway; stale/duplicate/rate/reconnect handling; real-HTTP E2E paper fills; decision-level backtest parity via recorded observations. No live venue adapter |

The only live venue currently wired into `trading-engine` is Jupiter V2
SOL/USDC, through both the automatic inventory rebalancer and the manual
quote-and-confirm UI/API. It remains fail-closed unless
`mode = "live"`, `AEGIS_SOLANA_LIVE_EXECUTION=true`, and
an explicit action opt-in (`AEGIS_SOLANA_REBALANCE_ENABLED=true` for automatic
rebalancing or `AEGIS_SOLANA_MANUAL_SWAPS_ENABLED=true` for manual swaps), a
Jupiter API key and wallet key, an API token, and migrated PostgreSQL
persistence are all present. Manual-only mode does not start automatic
rebalancing. Trading begins only
after an authenticated engine start; the daily and per-trade notional caps are
reserved durably before submission. An uncertain swap result engages the kill
switch and requires manual reconciliation. The automated path is not a
production-readiness claim: do not enable it with funds until it has been
independently reviewed and exercised on mainnet.

The manual interface does not submit CEX orders. It is available only in the
live-gated build, requires an authenticated API token and a started engine,
reuses the durable per-trade/daily risk caps, and requires a fresh quote plus an
explicit confirmation for each transaction.

Each submitted rebalance has a durable PostgreSQL attempt record. If the
process stops with an attempt still `pending` or `unknown`, live startup and
subsequent starts are blocked. Verify the stored signature against Solana RPC
and reconcile account positions before an operator marks that attempt
`reconciled`; never clear an unresolved attempt simply to resume trading.

## Architecture

```
                    WebSocket / gRPC Feeds
                            |
                            v
                    Market Data Adapter
                    (OKX / Binance / Bybit / Solana)
                            |
                            v
                   +--------+--------+
                   |                 |
                   v                 v
             Order Book        Cross-Venue
              Engine            Analyzer
                   |                 |
                   +--------+--------+
                            |
                            v
                     Strategy Engine
                   (pure, no I/O)
                            |
                            v
                       Risk Engine
                   Allow | Reduce
                  Reject | Halt
                            |
                            v
                     Execution Engine
                   (paper / Solana)
                            |
                            v
                   Position / PnL
                            |
                   +--------+--------+
                   v                 v
               Postgres           Redis
              (durable)        (hot state)
```

### Crate map

| Crate | Responsibility |
|---|---|
| `lq-types` | Domain primitives: `Exchange`, `Side`, `Price`, `Qty`, `Symbol`, `TimestampMs` |
| `lq-core` | `EventBus`, `Event` types, `EngineConfig`, `EngineState` |
| `lq-exchange` | Instrument specs, fee schedules, venue metadata |
| `lq-orderbook` | `OrderBook` (BTreeMap tick-based), `BookStore`, `MarketStateEngine` |
| `lq-market-data` | `FeedDecoder` trait, WebSocket transports (OKX, Binance, Bybit) |
| `lq-strategy` | `Strategy` trait, `MarketMakingStrategy`, `StrategyEngine` |
| `lq-risk` | `RiskEngine`, `RiskDecision`, configurable limits |
| `lq-execution` | `ExecutionVenue` trait, `PaperExecutionVenue`, `OrderStateMachine`, `PositionManager` |
| `lq-simulator` | `SyntheticMarketData`, `PaperExchange` (local matching) |
| `lq-backtest` | `BacktestRunner`, deterministic replay, `PerfMetrics` |
| `lq-persistence` | `PostgresStore`, `RedisHotState`, `PersistenceSink` |
| `lq-telemetry` | `Metrics`, `MetricsServer`, structured tracing |
| `lq-api` | Axum router, auth, control-plane handlers |
| `lq-sequencer` | Event-sourced log: WAL, snapshots, replay, `StateMachine`, `StateHash` |
| `lq-clob` | Order-level CLOB: price-time match, TIF, STP, cancel/replace, ST expiry |
| `lq-perps` | Subaccounts, IM/MM pre-trade checks, liquidation @ bankruptcy price, insurance, ADL, funding |
| `lq-oracle` | Multi-venue median aggregation (read path) + `OracleBook` circuit breakers (write path) |
| `lq-solana-types` | Solana-specific types: `SolanaProgram`, `AmmPoolState`, `Slot` |
| `lq-solana-data` | `SolanaDataAdapter`, `SolanaNormalizer`, slot tracking, reconnect |
| `lq-solana-execution` | `OrderIntent`, transaction building, submission, reconciliation |
| `lq-solana-mempool` | Yellowstone processed transaction monitor with optional program filters |

### Application binaries

| Binary | Purpose |
|---|---|
| `trading-engine` | Full pipeline: feeds, books, strategy, risk, execution, API, metrics |
| `market-data-service` | Market data collection and persistence only |
| `backtest-runner` | Deterministic backtest (prints result, exits) |
| `simulator` | Synthetic market + paper matching |
| `api-server` | Control-plane API backed by empty engine state |

## Data Flow

1. A `FeedDecoder` per venue normalizes venue-native JSON into `MarketEvent`s (Snapshot, Delta, Trade, Tick, Status) and publishes to the market bus topic.
2. `BookStore::ingest` applies snapshots/deltas with sequence-number checks. Gaps produce `IngestOutcome::Gap`; the book is flagged suspect and quoting halts.
3. `MarketStateEngine` computes `MarketState` (mid, microprice, imbalance, volatility, regime) from the book and trade flow.
4. `StrategyEngine` invokes registered `Strategy` implementations. Strategies are pure functions: they receive a `StrategyContext` and return `StrategyDecision`s (Quote, MarketOrder, StandDown, Hold).
5. Every order passes `RiskEngine::validate_order` which returns Allow, Reduce, Reject, or Halt.
6. `ExecutionVenue::place_order` submits the order. `PositionManager` tracks fills, positions, and realized PnL.

## Order Book

`OrderBook` uses `BTreeMap<u64, u64>` (tick -> quantity) for each side. Prices are stored as integer ticks derived from `Decimal` prices via the instrument's `tick_size`. This gives O(1) per-level upsert/delete and avoids floating-point comparison issues.

`BookStore` manages per-(venue, symbol) books and checks sequence contiguity on every delta. An out-of-order delta yields `IngestOutcome::Gap`, the book is flagged suspect, and quoting halts until a resync snapshot arrives. Binance depth20 (full snapshots every 100ms) needs no sequence bookkeeping; OKX/Bybit (incremental) do.

The book is disposable. Positions and PnL come from the `FillEvent` stream (`PositionManager` is the system of record). A wrong book cannot corrupt accounting; it only stops trading until resync.

## Solana Integration

Three crates under `crates/solana/`:

**`lq-solana-types`** defines `SolanaProgram` (Raydium AMM V4, CLMM, Cpmm, OpenBook V2, Jupiter V6, Pump.fun), `AmmPoolState` (reserves, sqrt_price, fee), `SolanaTrade`, `Slot`, and `OrderIntent`.

**`lq-solana-data`** provides `SolanaDataAdapter` which:
- Receives raw `MarketDataEvent`s (PoolState, Swap, LiquidityChange, Heartbeat)
- Normalizes them through `SolanaNormalizer` into Orbit Flare `MarketEvent`s
- Tracks slot lag per market for staleness detection
- Manages connection state with exponential-backoff reconnect
- Publishes to the shared `EventBus` market topic

**`lq-solana-execution`** provides:
- `OrderIntent` — transport-agnostic order description with slippage protection and TTL
- Jupiter Swap API v2 `/order` + `/execute` for bounded SOL/USDC swaps
- Fee-payer-checked Ed25519 transaction signing and execution-amount fill events
- SOL/USDC inventory rebalancing with explicit limits and a durable daily budget
- Fail-closed halt on an unknown submission outcome; automatic Raydium execution is not implemented

The separate **Solana Mempool** screen is a monitor-only Yellowstone Geyser
transaction subscription. It displays processed signatures, slots, fees,
program IDs, and transaction outcomes; it has no paper-order or on-chain trading
controls. Configure `AEGIS_SOLANA_GEYSER_ENDPOINT` and the optional provider
token `AEGIS_SOLANA_GEYSER_TOKEN` to enable it. `SOLANA_GEYSER_URL`,
`SOLANA_GEYSER_X_TOKEN`, `GEYSER_ENDPOINT`, and `GEYSER_X_TOKEN` are accepted
as aliases.
`AEGIS_SOLANA_GEYSER_PROGRAM_FILTERS`
can limit the subscription to comma-separated program IDs if the provider limits
broad transaction streams. The Yellowstone transport is enabled on Unix
deployment targets; Windows builds keep the feed offline.

## Event Model

All inter-component communication goes through `EventBus` topics:

| Topic | Capacity | Policy | Events |
|---|---|---|---|
| `market` | 4096 | `DropNewest` | Snapshot, Delta, Trade, Tick, Status |
| `execution` | 4096 | `Block` | New, Acknowledged, Fill, CancelRequested, Cancelled, Rejected, Expired, Trade |
| `control` | 64 | `Block` | Start, Stop, KillSwitch, Reset |

`DropNewest` on the market topic means events may be dropped under extreme load. This is safe because sequence gaps allow detection and resync. The counter `lq_topic_dropped_total` makes drops visible.

Execution and control topics use `Block`: dropping a fill, an ack, or a kill command corrupts state in a way that cannot be recovered. Backpressure is applied to the producer instead.

## Deterministic Replay

`BacktestRunner` replays a sequence of `MarketEvent`s through the full engine stack. Reproducibility guarantees:

1. The paper venue is created with `reject_prob = 0` (forced, not configurable).
2. Latency is disabled (no artificial delay).
3. Bus publishing is disabled (`with_publishing(false)`) so fills are applied synchronously instead of arriving via the async fan-out broker. The broker's delivery timing is not deterministic.
4. The venue RNG is seeded from `BacktestConfig::seed`.
5. The synthetic market generator (`SyntheticMarketData`) is a seeded random walk.

Same input events produce byte-identical `BacktestResult`. Tests assert this: `deterministic_across_runs`.

## Latency Methodology

The critical path is single-threaded: WS decode -> bus -> book ingest -> analytics -> strategy -> risk -> venue place. No `await` on this path, no locks on the hot path.

`Metrics` records `lq_latency_ns{stage}` histograms with per-stage labels. Benchmarked stage costs (approximate):

| Stage | Cost |
|---|---|
| Decode | ~20 us |
| Analytics | ~1 us |
| Strategy | ~0.9 us |
| Risk | ~7.5 us |

Against a default 250ms quote cadence, pipeline latency is sub-100 microseconds end-to-end.

Paper venue latency (`base_latency_ms` + jitter) is deliberately disabled in backtests for determinism.

## Benchmark Methodology

Criterion benchmarks live in each crate:

```sh
cargo bench --workspace
```

| Crate | Benchmark | What it measures |
|---|---|---|
| `lq-orderbook` | `orderbook`, `orderbook_benchmarks` | Snapshot apply, delta apply, analytics compute |
| `lq-market-data` | `decode` | Binance 20-level depth JSON decode |
| `lq-strategy` | `strategy` | Market-making decision cost |
| `lq-risk` | `risk` | Order validation cost |
| `lq-oracle` | `oracle` | Aggregation round, `apply_price` accept, gate check |

Benchmarks use `criterion` with `harness = false`. The `bench` profile includes debug symbols (`debug = 1`).

## Failure Recovery

- **WebSocket disconnect:** The transport emits `FeedStatus::Disconnected`. If `kill_switch_on_reconnect` is set, the risk engine halts and the engine cancels all working orders. Orders are suspect after disconnect; you stop, cancel, and resume only after `Resync` plus a fresh snapshot.
- **Stale data:** `kill_switch_on_stale` engages when no market event arrives within `stale_market_ms`. The book is flagged suspect and quoting halts.
- **Sequence gap:** `BookStore::ingest` detects out-of-order deltas. The book is flagged suspect until a resync snapshot arrives.
- **Solana slot lag:** `SolanaDataAdapter` tracks per-market slot lag. At `stale_slot_lag` it logs a warning; at `critical_slot_lag` it emits a warning suitable for alerting.
- **Kill switch:** Manual engagement via `POST /api/v1/control/kill`. Releases only via explicit `POST /api/v1/control/reset`.

## Testing

```sh
cargo test --workspace
cargo clippy --workspace --all-targets
```

Test categories:

- **Unit tests:** Every crate has inline tests. The order book tests gap detection, delta application, and book consistency. Strategy tests verify quote generation. Risk tests verify limit enforcement.
- **Determinism tests:** `deterministic_across_runs` runs the backtest twice with identical inputs and asserts byte-identical outputs (events seen, orders placed, fills, final equity, max drawdown).
- **Property-based:** `fills_when_book_crosses_quote` uses a crafted event sequence (snapshot + delta that crosses a resting bid) to verify fill generation.
- **Bus tests:** Verify subscriber ordering, drop counting for slow consumers, no-subscriber counting, and subscriber unregistration on drop.
- **Solana tests:** `processes_unique_events`, `drops_duplicate_slots`, `tracks_connection_state`, `intent_creation`, `intent_expiry`, `pool_mid_price`, `pool_fee_bps`.

## Running Locally

```sh
# Build
cargo build --release

# Deterministic backtest (20k synthetic events, seed 13)
cargo run -p backtest-runner --release -- --events 20000

# Paper trading engine + control-plane API + metrics
cargo run -p trading-engine --release
#   GET  http://localhost:8080/api/v1/state
#   POST http://localhost:8080/api/v1/control/start
#   GET  http://localhost:9100/metrics

# Standalone simulator
cargo run -p simulator --release

# Standalone market data collector
cargo run -p market-data-service --release
```

### Web dashboard

```sh
cd web
npm install
npm run dev          # http://localhost:5173 (proxies to engine API on :8080)
```

### Full stack with Docker

```sh
docker compose -f docker/docker-compose.yml up --build
#   http://localhost:18000   dashboard
#   http://localhost:18080   engine API
#   http://localhost:18080/metrics engine metrics
#   http://localhost:9090    Prometheus
#   http://localhost:3000    Grafana
```

## Configuration

All configuration lives in a single `EngineConfig` struct, deserialized from TOML. Every knob is explicit; nothing is magic.

```toml
mode = "paper"            # "paper" only. "live" is refused.
symbols = ["BTC-USDT"]
venues = ["paper", "simulated"]

[paper]
base_latency_ms = 2.0
latency_jitter_ms = 1.0
fill_fraction = 0.8
fee_rate_bps = 2.5
maker_rebate_bps = 0.5

[strategy.market_making]
enabled = true
half_spread_bps = 5.0
quote_qty = 0.01
inventory_max_qty = 0.5
quote_refresh_ms = 250

[risk]
max_position_qty = 1.0
max_order_qty = 0.1
max_open_orders = 50
max_daily_loss = 1000
kill_switch_on_stale = true
kill_switch_on_reconnect = true

[persistence]
enabled = false
postgres_url = "postgres://USER:PASSWORD@localhost:5432/liquidity"
redis_url = "redis://localhost:6379"
```

### Environment overrides

Every config field can be overridden by environment variable. Notable:

| Variable | Overrides |
|---|---|
| `LQ_CONFIG` | Path to TOML config |
| `API_TOKEN` | `[api] token` |
| `LQ_API_TOKEN` | `[api] token` (preferred alias) |
| `POSTGRES_URL` / `DATABASE_URL` | `[persistence] postgres_url` |
| `REDIS_URL` | `[persistence] redis_url` |
| `LQ_PERSISTENCE_ENABLED` | `[persistence] enabled` |
| `API_BIND` | `[api] bind` |
| `PORT` | API port when `API_BIND` is unset (Render) |
| `METRICS_BIND` | `[telemetry] metrics_bind` |
| `LQ_WEB_DIR` | Static dashboard directory (default `web/dist`) |
| `LQ_DISABLE_METRICS_PORT` | Disable the separate metrics listener; metrics remain on the API port |
| `AEGIS_CEX_API_KEY` | CEX API key (placeholder; live mode remains disabled) |
| `AEGIS_CEX_SECRET_KEY` | CEX HMAC secret (placeholder; live mode remains disabled) |
| `AEGIS_CEX_PASSPHRASE` | CEX API passphrase (placeholder; live mode remains disabled) |
| `AEGIS_CEX_ED25519_KEY` | Optional Ed25519 signing seed (hex) |
| `AEGIS_SOLANA_LIVE_EXECUTION` | Must be `true` to opt into the gated Solana live executor (default `false`) |
| `AEGIS_SOLANA_REBALANCE_ENABLED` | Must also be `true` to enable SOL/USDC automatic rebalancing (default `false`) |
| `AEGIS_SOLANA_MANUAL_SWAPS_ENABLED` | Separately enables authenticated manual Jupiter swaps (default `false`; does not enable rebalancing) |
| `AEGIS_SOLANA_JUPITER_API_KEY` | Jupiter Swap API v2 key |
| `AEGIS_SOLANA_PRIVATE_KEY` | Solana wallet key (base58 keypair or 32/64-byte hex; keep secret) |
| `AEGIS_SOLANA_TARGET_SOL_BPS` | Target SOL allocation in basis points (required for live mode) |
| `AEGIS_SOLANA_REBALANCE_DEVIATION_BPS` | Minimum allocation deviation before trading (required for live mode) |
| `AEGIS_SOLANA_MAX_TRADE_USDC_MICRO` | Per-trade notional cap in USDC micro-units |
| `AEGIS_SOLANA_MAX_DAILY_TRADE_USDC_MICRO` | UTC-day notional cap in USDC micro-units |
| `AEGIS_SOLANA_MIN_SOL_RESERVE_LAMPORTS` | Optional minimum SOL balance reserved for network fees |
| `AEGIS_SOLANA_MAX_SLIPPAGE_BPS` | Maximum slippage in basis points (1-100) |
| `AEGIS_SOLANA_REBALANCE_INTERVAL_SECS` | Rebalance polling interval (at least 30 seconds; default 60) |
| `SOLANA_RPC_URL` | TLS mainnet RPC endpoint |
| `AEGIS_SOLANA_GEYSER_ENDPOINT` | Yellowstone Geyser gRPC endpoint (optional feed; aliases: `SOLANA_GEYSER_URL`, `GEYSER_ENDPOINT`) |
| `AEGIS_SOLANA_GEYSER_TOKEN` | Optional Yellowstone provider token (aliases: `SOLANA_GEYSER_X_TOKEN`, `GEYSER_X_TOKEN`) |
| `AEGIS_SOLANA_GEYSER_PROGRAM_FILTERS` | Optional comma-separated base58 program IDs |

Render's `render.yaml` provisions the web service, Postgres, and Key Value
store in Singapore. Set `API_TOKEN` and exchange/wallet credentials in the
Render dashboard; never add real values to `.env.example`.
| `LQ_LOG_LEVEL` | `[telemetry] log_level` |
| `LQ_PERSISTENCE_ENABLED` | `[persistence] enabled` |

## Documentation

- `docs/ARCHITECTURE.md` -- system diagram, crate graph, event bus design
- `docs/DATA.md` -- event model, order book, persistence schema
- `docs/TRADING.md` -- strategy, execution, fee accounting
- `docs/RISK.md` -- limits, trip-wires, kill switch
- `docs/OPERATIONS.md` -- config reference, endpoints, metrics
- `docs/DEPLOYMENT.md` -- Docker, Compose, and Render deployment
- `docs/DEVELOPMENT.md` -- workspace layout, conventions, pitfalls

## License

Apache-2.0
