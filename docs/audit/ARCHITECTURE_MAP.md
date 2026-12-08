# AEGIS Architecture Map (as-built at `98ff5ef`)

- **Purpose:** describe the repository that actually exists, not the target design.
- **Baseline:** committed `98ff5ef`. Working-tree experiments are excluded and
  noted where relevant.
- **Related:** `docs/audit/REPOSITORY_AUDIT.md`, `docs/audit/FEATURE_GAP_MATRIX.md`.

---

## 1. One-paragraph architecture

AEGIS is a Rust workspace built around bounded, typed event buses. Market-data
adapters normalize exchange WebSocket messages into `MarketEvent`s; an order-book
store maintains an integer-tick/integer-lot L2 book with sequence-gap detection;
analytics derive `MarketState`; a strategy emits `QuoteIntent`s; a risk engine
validates orders; execution venues (paper, simulated, signed gateway, narrow
Solana-Jupiter live) own order state; `EngineState` is an in-memory projection
read by the Axum control-plane API, the React dashboard and the Ratatui TUI; a
CRC32 WAL and optional Postgres store provide durability; Prometheus metrics and
tracing provide observability. A separate FastAPI service in `restapis/` is a
quant-analysis product and is not part of the unified Rust deployment.

---

## 2. Workspace topology

```
Cargo workspace (35 members)
├─ Core types & runtime
│  ├─ lq-types          Decimal money, order enums, exchanges, symbols
│  ├─ lq-core           config, event bus, events, models, EngineState
│  └─ lq-exchange       instrument specs (tick/lot metadata)
├─ Market data & book
│  ├─ lq-market-data    OKX/Binance/Bybit WS, staleness watchdog
│  ├─ lq-orderbook      BTreeMap L2 book, gap detection, analytics
│  ├─ lq-solana-market-data  Raydium/OpenBook/Jupiter/Pump.fun, Geyser
│  └─ lq-solana-mempool      Geyser processed-tx monitor
├─ Decision & execution
│  ├─ lq-strategy       strategy trait + market making
│  ├─ lq-risk           limits, kill switch, stale check
│  ├─ lq-execution      venue trait, order state machine, paper venue
│  ├─ lq-gateway        signed client ingress (Ed25519 envelopes)
│  ├─ lq-mm-client      external strategy client
│  ├─ lq-solana-types   Solana program/market/slot types
│  └─ lq-solana-execution    Jupiter executor, signing, transactions
├─ Durability & scale
│  ├─ lq-sequencer      CRC32 WAL, snapshot, replay, state hash
│  ├─ lq-persistence    Postgres store (no SQLite)
│  ├─ lq-clob           price-time CLOB
│  ├─ lq-perps          margin & liquidation
│  ├─ lq-oracle         multi-venue oracle + circuit breakers
│  ├─ lq-indexer        Kafka/Redpanda projection + read API
│  └─ lq-consensus      openraft 3-node replication
├─ Interfaces & ops
│  ├─ lq-api            Axum control plane
│  ├─ lq-telemetry      tracing + Prometheus
│  ├─ lq-simulator      synthetic data
│  └─ lq-backtest       deterministic backtest
└─ apps (10 binaries)
   trading-engine, api-server, market-data-service, backtest-runner,
   simulator, gateway, indexer, raft-node, mm-client, tui
```

### Dependency direction (high level, no cycles)

```
lq-types ← lq-exchange ← lq-orderbook ← lq-market-data
   ← lq-core ← lq-risk ← lq-execution ← apps/trading-engine
        ↑          ↑
     lq-api     lq-strategy
```

`lq-execution` also depends on `lq-gateway`. `lq-solana-execution` depends on
`lq-solana-types`. `lq-indexer` and `lq-consensus` are largely independent
scaling components.

---

## 3. Runtime data flow (trading engine, paper mode)

```
Exchange WS / synthetic / Geyser
        │
        ▼
market-data adapters ── normalize ──► MarketEvent (Snapshot | Delta | Trade | Status)
        │
        ▼
bounded Market EventBus
        │
        ├──────────────► BookStore (lq-orderbook)
        │                   │  sequence check, gap => stale until resync
        │                   ▼
        │                AnalyticsEngine ──► MarketState (mid, spread, depth, regime, stale)
        │
        ▼
strategy (market making) ──► QuoteIntent / Order
        │
        ▼
RiskEngine::validate_order_at(order, mark, now)
        │   limits, kill switch, price deviation, rate
        │   NOTE: check_market(stale) is not invoked here
        ▼
ExecutionVenue (paper | simulated | gateway | solana live)
        │
        ▼
ExecutionEvent (Ack | Fill | Reject | Cancel)
        │
        ├──► EngineState projection (positions, orders, trades, inventory, risk, latency)
        │        │
        │        ├──► Axum API (/api/v1/state, /orders, /risk, /book, /stream)
        │        ├──► React dashboard / Ratatui TUI
        │        └──► Prometheus metrics
        │
        └──► WAL (lq-sequencer) + optional Postgres
```

### Important as-built facts

- The **strategy path** calls `risk.validate_order_at` at
  `apps/trading-engine/src/engine.rs:1266` before `place_order` at `:1296`.
- There is **no manual order route** in `crates/api/src/lib.rs` at HEAD. The
  routes are state/stream/positions/inventory/orders/market-state/risk/book/
  log/solana-mempool/solana-swap/control. A paper order ticket exists only as a
  broken working-tree experiment.
- `EngineState` is a **projection**, not a ledger. It has no `cash`,
  `reserved_cash` or `available_cash` at HEAD.
- The API is a **reader plus control-event publisher** (`start/stop/reset/kill`)
  over a broadcast channel to the engine. It is not a second engine.
- Market order fills in the paper venue occur at **best touch ± configured
  slippage bps** in one shot (`crates/execution/src/paper.rs:319–360`). There is
  no depth walk.
- Resting limit orders fill only when an external caller invokes
  `report_fill`; the paper venue does not self-match on market updates.

---

## 4. State ownership and command paths

### State

| State | Owner | Storage |
|---|---|---|
| Book / sequence | `lq-orderbook::BookStore` | in-memory `DashMap<(Exchange,Symbol)>` |
| Market analytics | `lq-core::EngineState.market_state` | in-memory |
| Positions / orders / trades / inventory | `lq-core::EngineState` | in-memory projection |
| Risk status | `lq-risk::RiskEngine` + `EngineState.risk` | in-memory |
| Account cash / reservations | **none at HEAD** | — |
| Execution journal | `lq-sequencer` WAL | local file |
| Durable market/execution/attempts | `lq-persistence::PostgresStore` (optional) | Postgres |
| Cluster state | `lq-consensus` | Raft log/state |

### Control

```
Web/TUI/HTTP ──► lq-api (Axum)
                  ├─ GET state/read endpoints ──► EngineState
                  ├─ POST /control/{start,stop,reset,kill} ──► ControlEvent broadcast
                  ├─ POST /solana/swap[/quote] ──► Solana swap channel (live-gated)
                  └─ GET /metrics ──► Prometheus registry
```

The engine consumes `ControlEvent`s in its main select loop. Kill is a risk-engine
flag plus state sync; there is no cancel-all/flatten-all workflow.

---

## 5. Execution venue abstraction

`lq-execution::venue::ExecutionVenue`:

```rust
fn venue(&self) -> Exchange;
async fn place_order(&self, order: &mut Order) -> Result<OrderPlacement, VenueError>;
async fn cancel_order(&self, order_id: Uuid) -> Result<(), VenueError>;
async fn cancel_all(&self, symbol: Option<&Symbol>) -> Result<usize, VenueError>;
async fn get_order_status(&self, order_id: Uuid) -> Result<OrderStatus, VenueError>;
async fn get_position(&self, symbol: &Symbol) -> Result<Position, VenueError>;
```

| Venue | Implementation | Live? | Notes |
|---|---|---|---|
| `Paper` / `Simulated` | `paper.rs` | no | latency, reject probability, slippage, fees, external `report_fill` |
| CEX (Binance/Bybit/OKX) | not wired | no | live engine startup bails if any live CEX venue configured (`engine.rs:158–161`) |
| Signed gateway | `lq-gateway` | paper-only | Ed25519 client envelopes, nonce/rate/replay limits |
| Solana / Jupiter | `lq-solana-execution::live` | opt-in | automatic rebalancer + manual quote/confirm |

### Order statuses at HEAD

`Created → Submitted → Acknowledged → PartiallyFilled → Filled`,
plus `CancelRequested → Cancelled`, `Rejected`, `Expired`.

Missing: `RiskApproved`, `Failed`, `Unknown`. A post-submit timeout therefore
cannot be represented as "may have been accepted"; it collapses into an error or
remains `Submitted`.

---

## 6. Live-trading gating (as-built)

`apps/trading-engine/src/engine.rs:153–178` enforces:

```
if mode == Live:
    require a Solana live path enabled (rebalancer or manual swaps)
    reject any live CEX venue
    require API_TOKEN or LQ_API_TOKEN
    require LQ_PERSISTENCE_ENABLED=true
if mode != Live and Solana live path enabled:
    bail ("Solana live execution requires mode = live")
```

`crates/solana/execution/src/live.rs` adds:

- `AEGIS_SOLANA_LIVE_EXECUTION=true`
- `AEGIS_SOLANA_JUPITER_API_KEY`
- `AEGIS_SOLANA_PRIVATE_KEY` (read from environment)
- explicit per-action opt-ins (`AEGIS_SOLANA_REBALANCE_ENABLED`,
  `AEGIS_SOLANA_MANUAL_SWAPS_ENABLED`)
- migrated Postgres risk-budget store
- unresolved-attempt block on startup
- daily/per-trade notional reservations
- kill switch on uncertain outcome

**Conclusion:** live CEX is not implemented at all; Solana live is narrow,
multi-gated and explicitly "not mainnet-verified" in the README. Live trading is
disabled by default (`Mode::Paper`, `EngineConfig::default`).

**But:** the configuration model places signing/exchange secrets in the hosted
Render environment (`render.yaml`), which violates the playbook architecture
rule. See `SECURITY_FINDINGS.md` F-01.

---

## 7. Persistence and replay

| Mechanism | Location | Properties |
|---|---|---|
| Order WAL | `lq-sequencer::wal` | length-prefixed JSON, CRC32, fsync-per-append default |
| Snapshot | `lq-sequencer` | after committed sequence; state hash |
| Replay | `lq-sequencer` | ordered replay, state hash equality |
| Postgres | `lq-persistence::postgres` | `market_data`, `executions`, `order_events`, `solana_daily_risk_budget`, `solana_execution_attempts` |
| Redis | declared in Render | not authoritative; usage limited |

There is **no SQLite** dependency and no local account/journal database. The
playbook's local-first trader model expects SQLite + vault; both are absent.

---

## 8. Deployment topology (as-built)

```
                    ┌──────────────────────────────┐
Browser ───────────►│ Render web service: aegis     │
                    │  Rust trading-engine          │
                    │  serves /api + web/dist       │
                    └───────┬─────────────┬────────┘
                            │             │
                  ┌─────────▼───┐   ┌─────▼─────────┐
                  │ Render      │   │ Render Key    │
                  │ Postgres    │   │ Value (Redis) │
                  └─────────────┘   └───────────────┘

GitHub main ──► CI (fmt/clippy/test/web/docker) ──► Render deploy hook ──► live health poll
```

- `Dockerfile`: 3-stage (web build → Rust release → Debian runtime), non-root
  UID 65532, serves `web/dist` from the engine.
- `render.yaml`: Postgres + Key Value + one web service, auto-deploy on main.
- `docker-compose.yml`: **different product** — builds `restapis/` (FastAPI) and
  a separate web container. This inconsistency is a developer-onboarding trap.
- `restapis/`: FastAPI quant/analysis API; not part of the Rust deployment.
- CI: `.github/workflows/ci-cd.yml` runs fmt, clippy, tests, web build, Docker
  smoke and Render deploy. It has no secret scan, dependency audit, container
  scan, staging environment or signed artifacts.

---

## 9. Trust boundaries and security-relevant edges

```
[Untrusted] Internet browser
      │  CORS reflects any Origin; auth only if API_TOKEN set
      ▼
[Boundary A] Axum control plane ──► EngineState / ControlEvent / Solana swap channel
      │
      ├── [Boundary B] Market data WebSockets (external exchanges/Solana RPC)
      │
      ├── [Boundary C] Solana signing key from environment → executor
      │        (no vault, no keychain, no preflight simulation)
      │
      └── [Boundary D] Postgres / Redis / Render platform secrets
               (exchange + Solana private keys declared here)
```

Boundary A is the weakest: command endpoints are unauthenticated unless an
operator sets a token, and CORS is permissive. Boundary C violates the "cloud
must never hold signing keys" rule when deployed to Render. Boundary D stores
secrets in the platform env rather than a local vault.

There is **no tenant boundary** because there is no account model.

---

## 10. Target architecture mapping (what must be added, not built yet)

The playbooks converge on this target. The gaps are marked.

```
Market adapters → bounded bus → BookStore/pool cache → strategy
      → unified RiskGate (ApprovedOrder capability)   [MISSING]
      → execution coordinator (lifecycle + idempotency + reconciliation) [PARTIAL]
      → execution bus → ledger (reservations by order id) [MISSING]
      → WAL/SQLite + snapshots [WAL PRESENT, SQLite MISSING]
      → canonical EngineState/API [PARTIAL]
      → TUI/web [PARTIAL]

Separately (must not block local trading):
Cloud account plane: identity → devices → entitlements → billing webhooks
      → managed Postgres; object storage; OTel/Sentry   [ALL MISSING]
```

Binding rules for the target:

1. Cloud is never in the synchronous local order path.
2. Cloud never holds exchange keys, seed phrases or signing keys.
3. No f64 in authoritative balances, quantities, fees or ledger postings.
4. Every order path passes the same risk gate and receives an approved capability.
5. Timeout after submit becomes `Unknown` and triggers reconciliation, never
   blind resubmission.
6. Live trading stays opt-in and separately gated.

---

## 11. Known structural risks in the current design

| Risk | Why it matters | Where |
|---|---|---|
| Projection-as-ledger | Account truth can diverge or be absent | `lq-core::state`, `lq-api` |
| Risk not a chokepoint | New callers can skip validation | `lq-risk`, `engine.rs` |
| External fill driver | Paper limits can hang unfilled | `paper.rs::report_fill` |
| No `Unknown` state | Timeout ambiguity can cause double submit | `lq-types::orders` |
| Postgres-only durability | Local-first product cannot persist without a DB | `lq-persistence` |
| Permissive CORS + optional auth | Hosted demo command surface | `lq-api` |
| Secrets in cloud env | Violates architecture rule | `render.yaml` |
| Two deployment stories | Onboarding and release confusion | `Dockerfile` vs `docker-compose.yml` |
