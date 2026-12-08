# AEGIS Repository Audit (Week 1 / Milestone M0)

- **Audit date:** 2026-12-08
- **Repository:** `C:\Users\Surujkalita\Documents\aegis` (`github.com/SURUJ404/Aegis`)
- **Baseline commit:** `98ff5ef` (`release`, branch `main`)
- **Audit scope:** read-only reconnaissance against both supplied playbooks
  (`AEGIS_Copilot_Engineering_Upgrade_Playbook.pdf`, `AEGIS_Build_to_Launch_and_Subscriptions_Playbook.pdf`).
- **Code changes in this milestone:** none. Only documentation was added.
- **Live trading touched:** no. Live trading remains opt-in and disabled by default.

> Evidence rule used throughout: every status below is derived from the checked-out
> source at `98ff5ef`, not from README claims or prior docs. Where the working tree
> differs, the difference is recorded separately as **BROKEN**.

> **Post-audit disposition (Week 1 close):** the broken dirty tree was preserved
> unchanged on branch `wip/paper-ledger-attempt-20261208` (`a694e78`, do not
> merge). `main` was restored to the green baseline and Week 2 rebuilt the ledger
> with `Decimal`. The broken-tree findings below document the Week 1 starting
> state and remain historically accurate.

---

## 1. Executive summary

AEGIS is a substantial Rust workspace with a working local paper/backtest engine,
a real control-plane API, an L2 order book with sequence-gap detection, a React
dashboard, a Ratatui TUI, a Postgres persistence path, a CRC-protected WAL and a
narrow, heavily gated Jupiter/Solana live path. The committed baseline is green.

It is **not** yet the product described by the two playbooks. The largest gaps are:

1. **No reserved-cash / order-reservation ledger at all at HEAD.** `cash`,
   `reserved_cash`, `available_cash()`, reserve/release and per-order
   reservations do not exist in the committed source.
2. **No unified capability-based pre-trade risk gate.** Risk checks exist but are
   callable and bypassable; no `ApprovedOrder` capability type exists, and the
   stale-market check is not on the order path.
3. **Paper execution has no L2 depth sweep.** Market orders fill wholesale at
   touch + fixed slippage; resting limits only fill when an external caller
   reports a fill.
4. **Order lifecycle lacks `Unknown` / `Failed` and post-submit reconciliation.**
   Timeout semantics required by the playbook are not representable.
5. **No local vault / OS keychain.** The Solana signing key is read directly from
   `AEGIS_SOLANA_PRIVATE_KEY`.
6. **No SaaS account plane, subscriptions, entitlements, billing or tenant
   isolation.** The entire M4/M5/M6 cloud layer is missing.
7. **The current working tree is broken and uncommitted.** `cargo check` and the
   web build both fail. It must not be committed as-is.

The committed baseline itself is healthy: `cargo fmt`, `cargo clippy -D warnings`,
`cargo test --workspace --locked` (399 passed / 0 failed / 1 ignored across 77
test binaries) and `web` production build all pass.

---

## 2. Baseline evidence

All commands were run in an isolated worktree at `98ff5ef`
(`%TEMP%\aegis-head-audit`) so the dirty working tree could not contaminate the
baseline.

| Gate | Command | Result | Evidence file |
|---|---|---|---|
| Format | `cargo fmt --all -- --check` | **PASS** (no diff) | `baseline_check.log` |
| Lint | `cargo clippy --workspace --all-targets -- -D warnings` | **PASS** (exit 0, no diagnostics) | `baseline_clippy_head.log` |
| Tests | `cargo test --workspace --locked` | **PASS** — 399 passed, 0 failed, 1 ignored, 77 binaries | `baseline_test_head.log` |
| Web | `npm ci && npm run build` in `web/` | **PASS** | `baseline_web_head.log` |
| Toolchain | no `rust-toolchain.toml`; workspace `edition = "2021"`, `resolver = "2"` | n/a | `Cargo.toml` |

### Working tree (NOT the baseline)

`git status` at audit time: **20 modified files + 13 untracked paths**. The
working tree attempts a manual paper-order/ledger feature and is internally
inconsistent:

| Gate | Result | Exact evidence |
|---|---|---|
| `cargo check` | **FAIL** | `error[E0432]: unresolved import state::EngineState` at `crates/core/src/lib.rs:23` — `baseline_worktree_check.log` |
| `web/npm run build` | **FAIL** | `TS2305`: no exported member `PaperOrderRequest`, `PaperOrderResponse`, `PaperOrderError` from `../api`, imported by `web/src/components/Controls.tsx:4` — `baseline_worktree_web.log` |

> **Methodology note:** the dirty tree was verified with an isolated
> `CARGO_TARGET_DIR=target-wt`. Cargo worktrees that share one `target/`
> directory can serve fresh-looking artifacts from another worktree and mask a
> broken tree. Always use a distinct target dir per worktree for baseline claims.

Root cause: `crates/core/src/state.rs` and `crates/risk/src/engine.rs` have their
entire original implementations commented out, and `state.rs` appends a new
`PaperAccount` whose fields are `f64`. `crates/execution/src/paper.rs` imports
`lq_core::state::PaperAccount`, which no longer exists through the compiled path.
See `BLOCKERS.md` B-01.

**Baseline definition for all future work:** committed `98ff5ef`. The dirty
working tree is evidence of an abandoned/partial change, not a feature.

---

## 3. Workspace inventory

35 workspace members: 25 library crates + 10 application binaries.

### Library crates (`crates/`)

| Area | Crate | Responsibility |
|---|---|---|
| Types | `lq-types` | `Decimal` money/price/qty, order enums, exchanges, symbols, time |
| Core | `lq-core` | Config, event bus, events, models, `EngineState` |
| Exchange | `lq-exchange` | Instrument specs, tick/lot metadata |
| Book | `lq-orderbook` | `BTreeMap<PriceTick,u64>` L2 book, gap detection, analytics |
| Market data | `lq-market-data` | OKX / Binance / Bybit WebSocket adapters, staleness watchdog |
| Strategy | `lq-strategy` | Strategy trait, baseline market-making |
| Risk | `lq-risk` | Limits, kill switch, stale check, reject reasons |
| Execution | `lq-execution` | Venue trait, order state machine, paper venue, live CEX stub |
| Gateway | `lq-gateway` | Signed client ingress, nonce/rate/replay limits |
| MM client | `lq-mm-client` | External strategy client over signed gateway |
| Simulator | `lq-simulator` | Synthetic market data |
| Backtest | `lq-backtest` | Deterministic replay/backtest |
| Persistence | `lq-persistence` | Postgres store (Postgres only) |
| Telemetry | `lq-telemetry` | Tracing + Prometheus metrics |
| API | `lq-api` | Axum control plane, optional bearer auth, CORS, rate limit |
| Sequencer | `lq-sequencer` | CRC32 WAL, snapshots, replay, state hash |
| CLOB | `lq-clob` | Price-time matching, TIF, STP |
| Perps | `lq-perps` | Margin & liquidation |
| Oracle | `lq-oracle` | Multi-venue oracle + circuit breakers |
| Indexer | `lq-indexer` | Kafka/Redpanda event projection |
| Consensus | `lq-consensus` | openraft 3-node replication |
| Solana | `lq-solana-market-data` | Raydium/OpenBook/Jupiter/Pump.fun, Geyser |
| Solana | `lq-solana-types` | Program/market/slot types |
| Solana | `lq-solana-execution` | Jupiter executor, signing, transactions |
| Solana | `lq-solana-mempool` | Geyser processed-tx monitor |

### Binaries (`apps/`)

`trading-engine`, `market-data-service`, `backtest-runner`, `simulator`,
`api-server`, `gateway`, `indexer`, `raft-node`, `mm-client`, `tui`.

### Other top-level components

- `web/` — React 18 + Vite + TypeScript dashboard (`EngineApp.tsx`, `Terminal.tsx`, `api.ts`).
- `restapis/` — separate FastAPI quant service; **not** deployed by `Dockerfile`/`render.yaml`.
- `Dockerfile` — unified 3-stage build of `trading-engine` + `web/dist`.
- `docker-compose.yml` — builds the **FastAPI** app (`restapis/`), not the Rust engine; inconsistent with the production path.
- `render.yaml` — Render blueprint for the Rust engine + managed Postgres + Key Value.
- `.github/workflows/ci-cd.yml` — fmt/clippy/tests/web/docker/deploy.
- `docs/` — prior architecture, gap, audit and operations docs (partly stale).

---

## 4. What is genuinely present and works

| Capability | Evidence | Status |
|---|---|---|
| Deterministic event bus with bounded policies | `crates/core/src/bus.rs` | PRESENT |
| L2 book with integer ticks/lots, sequence gap detection, resync | `crates/orderbook/src/book.rs`, `engine.rs` (`IngestOutcome::Gap`, `total_gap_count`) | PRESENT |
| Market-data staleness watchdog + reconnect resync signal | `crates/market-data/src/*`, `FeedStatus::Stale/Resync` | PRESENT |
| Decimal money types | `crates/types/src/money.rs` (`Price`, `Qty`, `Amount = Decimal`; `Money(Decimal)`) | PRESENT |
| Order state machine with illegal-transition and duplicate-fill rejection | `crates/execution/src/state_machine.rs` | PRESENT (but see lifecycle gap) |
| Risk limits + kill switch + reject breakdown | `crates/risk/src/engine.rs` (`validate_order_at`, `set_kill_switch`, `stats`) | PRESENT |
| Paper venue with latency, rejection probability, slippage, fees, partial fills via `report_fill` | `crates/execution/src/paper.rs` | PRESENT |
| Deterministic backtest | `crates/backtest`, `apps/backtest-runner` | PRESENT |
| Axum control plane + state/orders/risk/book endpoints | `crates/api/src/lib.rs` routes 122–142 | PRESENT |
| Optional bearer auth (constant-time compare) | `crates/api/src/lib.rs:41–78, 222–276` | PRESENT (opt-in) |
| CRC32 WAL with fsync, replay and state hash | `crates/sequencer/src/wal.rs` | PRESENT |
| Postgres event/market/order/attempt store | `crates/persistence/src/postgres.rs` | PRESENT |
| Solana live path gated by mode + multiple opt-ins + token + Postgres | `apps/trading-engine/src/engine.rs:153–178`, `crates/solana/execution/src/live.rs` | PRESENT (narrow) |
| CI: fmt, clippy, tests, web build, Docker smoke, Render deploy | `.github/workflows/ci-cd.yml` | PRESENT |

### Test investment

408 `#[test]` / `#[tokio::test]` attributes across the workspace. Baseline run:
**399 passed, 0 failed, 1 ignored**. This is a credible test base to build on.

---

## 5. Requirement status summary (detail in `FEATURE_GAP_MATRIX.md`)

Legend: **PRESENT** = meets requirement; **PARTIAL** = some code/behavior exists;
**MISSING** = no implementation; **BROKEN** = present but fails to build/behave;
**UNSAFE** = present but violates a safety rule.

| # | Playbook requirement | Status | One-line evidence |
|---|---|---|---|
| R-01 | Repository reconnaissance report | **PRESENT** | this document + `ARCHITECTURE_MAP.md` |
| R-02 | Exact money type (no f64) | **PRESENT** | `lq-types::Money(Decimal)`, book integer ticks/lots |
| R-03 | Reserved cash / available cash | **MISSING** | no `PaperAccount`/`reserved_cash` anywhere at HEAD |
| R-04 | Per-order reservations (reserve/release/partial) | **MISSING** | no reservation record or order-ID keyed ledger |
| R-05 | Ledger invariant + race tests | **MISSING** | no ledger to test |
| R-06 | Unified pre-trade risk gate | **PARTIAL** | `RiskEngine::validate_order_at` exists; not a capability gate; callers not enforced |
| R-07 | Stale/crossed market rejection on every order path | **PARTIAL** | `check_market` exists but is never called on order submission |
| R-08 | Token-2022 / mint policy checks | **MISSING** | no token2022/freeze/transfer-hook code |
| R-09 | Canonical order lifecycle incl. `Failed`/`Unknown` | **PARTIAL** | 9 states; no `Failed`, no `Unknown`, no reconciliation |
| R-10 | Idempotent cancel/fill + duplicate handling | **PARTIAL** | duplicate fill rejected in state machine; no idempotency key on API |
| R-11 | CEX L2 depth-sweep simulation | **MISSING** | market fill = touch ± fixed bps; no multi-level walk |
| R-12 | Partial fills / VWAP / worst price / slices | **MISSING** | no sweep result type |
| R-13 | Paper limit vs market vs marketable-limit behavior | **PARTIAL** | market fills at touch; limit rests; no marketable-limit sweep |
| R-14 | API canonical state ownership | **PARTIAL** | API reads `EngineState`; state has no cash/reserved; no single ledger owner |
| R-15 | API paper order + cancel endpoints with auth/idempotency | **MISSING** (HEAD) / **BROKEN** (working tree) | not in HEAD routes; working-tree types missing from `web/src/api.ts` |
| R-16 | Safe CORS allowlist | **UNSAFE** | `crates/api/src/lib.rs:281–308` reflects any `Origin` |
| R-17 | Auth by default | **UNSAFE** | `ApiState::new` sets `token: None`; auth only if env token present |
| R-18 | Request size/rate limits / request IDs | **PARTIAL** | global token bucket; no body limit, no request IDs |
| R-19 | WAL durability + crash safety | **PRESENT** | CRC32 + fsync in `lq-sequencer` |
| R-20 | SQLite local store + snapshots | **PARTIAL** | WAL/snapshot in sequencer; **no SQLite** (Postgres only) |
| R-21 | Deterministic 15-min replay / state hash | **PRESENT** | sequencer replay + hash |
| R-22 | Restart reconciliation with venues | **PARTIAL** | Solana attempt block/reconcile; no CEX/paper open-order reconciliation |
| R-23 | Local encrypted vault + OS keychain | **MISSING** | no keyring/argon2/aes-gcm deps |
| R-24 | Signer capability boundary (no raw keys) | **PARTIAL** | executor owns key; still bootstrap from env, no vault |
| R-25 | Solana pool-family quoting (CP/CLMM/DLMM) | **PARTIAL** | market-data pool models; execution uses Jupiter aggregator |
| R-26 | Transaction simulation before signing | **MISSING** | no simulate/preflight call |
| R-27 | Token risk / mint policy gates | **MISSING** | none |
| R-28 | TWAP / Iceberg / Chase-Limit | **MISSING** | no algo modules |
| R-29 | Delta hedge / Geyser monitor | **PARTIAL** | Geyser monitor exists; no delta hedge |
| R-30 | Kill workflow (stop/cancel/flatten distinct) | **PARTIAL** | kill switch exists; flatten-all not implemented |
| R-31 | TUI + web mode indicator, scorecard, ticket preview | **PARTIAL** | TUI/web exist; canonical cash/scorecard missing; ticket broken in WT |
| R-32 | Cloud account plane (identity/devices/tenants) | **MISSING** | no users/devices/tenants tables or service |
| R-33 | Subscriptions / entitlements | **MISSING** | no plans, subscriptions, entitlements |
| R-34 | Billing provider + verified webhook inbox | **MISSING** | no Razorpay/Stripe/billing code |
| R-35 | Managed Postgres cloud schema + RLS | **MISSING** | only trading tables exist |
| R-36 | Object storage / telemetry / Sentry / OTel | **MISSING** | none |
| R-37 | Tenant isolation / IDOR tests | **MISSING** | no tenant model |
| R-38 | CI secret scan / dependency audit / container scan | **MISSING** | CI has none |
| R-39 | Signed/checksummed releases + SBOM | **MISSING** | no release artifacts |
| R-40 | Cloud must not hold exchange/Solana secrets | **UNSAFE** | `render.yaml` declares exchange + Solana private keys |
| R-41 | Live trading opt-in, disabled by default | **PRESENT** | `Mode::Paper` default; live CEX bails; Solana multi-gated |
| R-42 | Staging vs production separation, immutable image | **MISSING** | single `production` environment, auto-deploy on main |

---

## 6. Critical architecture mismatches

1. **Two products in one repo, one deployment path.** `restapis/` (FastAPI quant
   service) is what `docker-compose.yml` builds; `Dockerfile`/`render.yaml` deploy
   the Rust `trading-engine`. This is confusing but not currently a production
   defect because Render uses the Rust path.
2. **State is a projection, not a ledger.** `EngineState` holds positions, orders,
   trades and inventory. There is no account/ledger owner with reserved funds.
   The working tree tries to bolt one on with `f64`, which is forbidden.
3. **Risk is a library, not a chokepoint.** The strategy path calls
   `validate_order_at`; the API (working tree) calls it too. Nothing forces a new
   caller to do so. There is no `ApprovedOrder` capability and no single dispatch
   function.
4. **Execution does not own the lifecycle end-to-end.** `PaperExecutionVenue`
   fills market orders locally but relies on an external `report_fill` for limits.
   There is no coordinator, no timeouts, no `Unknown` state, no reconciliation.
5. **Cloud/secrets boundary is inverted.** The playbook says cloud must never hold
   exchange secrets or signing keys. `render.yaml` declares `AEGIS_CEX_API_KEY`,
   `AEGIS_CEX_SECRET_KEY`, `AEGIS_CEX_PASSPHRASE`, `AEGIS_SOLANA_PRIVATE_KEY` and
   `AEGIS_SOLANA_JUPITER_API_KEY` on the hosted service.
6. **No SaaS plane.** M4–M6 are greenfield: no identity, tenancy, plans,
   entitlements, billing, cloud schema, object storage or telemetry integration.

---

## 7. Prioritized technical debt

Priority = safety/business risk × blocking effect. IDs are referenced by the
roadmap and blockers.

| ID | Priority | Debt | Why it matters | Target |
|---|---|---|---|---|
| TD-01 | **P0** | Broken, uncommitted working tree (`EngineState`/`RiskEngine` commented out; f64 `PaperAccount`; web types missing) | Blocks all implementation; cannot trust a baseline | Week 1 close |
| TD-02 | **P0** | No authoritative account ledger / reserved funds | Double-spend and accounting drift; demo cannot show real cash | Weeks 2–3 |
| TD-03 | **P0** | Risk gate bypassable; stale check not on order path | Orders can be submitted during stale/illiquid markets | Weeks 2–3 |
| TD-04 | **P0** | Cloud blueprint declares signing/exchange secrets | Direct violation of the architecture rule; credential theft risk | Week 4 |
| TD-05 | **P0** | No canonical order lifecycle (`Unknown`/`Failed`, reconciliation, idempotency) | Double submission / lost orders after timeout | Weeks 3–4 |
| TD-06 | **P1** | No L2 depth sweep / partial-fill realism | Paper P&L misleading; no slippage scorecard | Week 5 |
| TD-07 | **P1** | API auth/CORS/rate limit unsafe by default | Hosted demo is effectively public if `API_TOKEN` unset | Week 4 |
| TD-08 | **P1** | No SQLite/local vault; Postgres-only persistence | Local-first product promise unmet | Weeks 6–7 |
| TD-09 | **P1** | No web paper ticket wiring at HEAD; WT broken | M3 trader workflow cannot be demonstrated | Weeks 8 |
| TD-10 | **P2** | No TWAP/Iceberg/Chase; no kill flatten workflow | Pro/Desk feature set missing | Weeks 9–10 |
| TD-11 | **P2** | No Token-2022/mint policy; no tx simulation | Solana live remains unsafe to expand | Weeks 9–10 |
| TD-12 | **P2** | No cloud identity/tenant/billing/entitlements | Subscription business impossible | Weeks 9–11 |
| TD-13 | **P2** | CI lacks secret/dependency/container scans, signed artifacts | Release integrity and supply-chain risk | Week 11 |
| TD-14 | **P3** | Prior docs overstate status; README uses `[IMPLEMENTED]` for unimplemented cloud features | Misdirects reviewers and operators | Week 2 |
| TD-15 | **P3** | `docker-compose.yml` builds a different product than production | Onboarding trap | Week 11 |

---

## 8. Top five highest-risk gaps

1. **Accounting is not authoritative** — no ledger, no reservations, no f64 ban
   enforcement at runtime. (TD-02)
2. **Risk can be bypassed** — no capability type, stale check not invoked before
   dispatch. (TD-03)
3. **Cloud secret boundary is violated by configuration** — hosted service
   declares exchange/Solana keys. (TD-04)
4. **Order lifecycle cannot represent uncertainty** — no `Unknown`, no
   reconciliation, no idempotency key. (TD-05)
5. **Commercial layer is entirely absent** — no account plane, entitlements or
   billing. (TD-12)

---

## 9. Audit constraints and residual uncertainty

- This audit did not execute live exchange, Solana mainnet, Render, Razorpay or
  Kafka/Postgres integration paths. Their status is based on source inspection.
- The Docker image was not rebuilt during Week 1; CI configuration was inspected,
  not run end-to-end.
- `docs/GAP_ANALYSIS.md`, `docs/AUDIT.md` and `docs/PROD_TEST_REPORT.md` predate
  this audit. They are useful context but contain optimistic or stale claims;
  this audit supersedes them for planning.
- Test counts are from the committed baseline only. The dirty working tree does
  not compile and has no valid test result.

---

## 10. Reproduction commands

```powershell
# Baseline (isolated worktree)
git worktree add "$env:TEMP\aegis-head-audit" 98ff5ef
cd "$env:TEMP\aegis-head-audit"
$env:CARGO_TARGET_DIR="$env:TEMP\aegis-target-head"
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --locked
cd web; npm ci; npm run build

# Working tree (expected to fail until B-01 is resolved)
cd C:\Users\Surujkalita\Documents\aegis
$env:CARGO_TARGET_DIR="C:\Users\Surujkalita\Documents\aegis\target-wt"
cargo check --workspace --all-targets
cd web; npm run build
```
