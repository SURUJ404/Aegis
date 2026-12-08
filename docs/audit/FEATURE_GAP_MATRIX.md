# AEGIS Feature Gap Matrix

- **Baseline:** `98ff5ef` (committed HEAD)
- **Audit date:** 2026-12-08
- **Legend:** **PRESENT** · **PARTIAL** · **MISSING** · **BROKEN** · **UNSAFE**
- **Rule:** a requirement is PRESENT only when code, tests and runtime wiring all
  agree. A type or helper alone is PARTIAL.
- Working-tree-only attempts are marked **BROKEN (WT)** and are not counted as
  progress toward any milestone.

> This matrix is the **Week 1 snapshot at `98ff5ef`**. Week 2 subsequently
> implemented the authoritative `Decimal` ledger and order-ID reservations; live
> status is tracked in `docs/roadmap/IMPLEMENTATION_STATUS.md`, not by rewriting
> this audit snapshot.

Columns:
- **Evidence** = exact path/symbol inspected at HEAD.
- **Acceptance** = the evidence that will move the row to PRESENT.

---

## A. Milestone M0 — Baseline and reconnaissance

| ID | Requirement | Evidence | Status | Gap / risk | Target | Acceptance |
|---|---|---|---|---|---|---|
| R-01 | Workspace/crate/binary inventory | `Cargo.toml` (35 members), this audit | **PRESENT** | None | M0 | inventory reviewed |
| R-01b | Money representation audit | `crates/types/src/money.rs`; `crates/orderbook/src/book.rs` (integer ticks/lots) | **PRESENT** | None | M0 | recorded |
| R-01c | Baseline green build/test | `baseline_*_head.log` | **PRESENT** | None | M0 | 399/0/1, clippy clean, web build |
| R-01d | Dirty-tree status recorded | `git status`; `cargo check` E0432; web TS2305 | **BROKEN** | Blocks every later workstream | M0 | decide stash/revert/rework |
| R-01e | Prior docs reconciled | `docs/GAP_ANALYSIS.md`, `docs/AUDIT.md`, `docs/PROD_TEST_REPORT.md` | **PARTIAL** | Optimistic/stale claims remain in repo | M0 | this audit supersedes for planning |

---

## B. Milestone M1 — Ledger precision and reserved funds

| ID | Requirement | Evidence | Status | Gap / risk | Target | Acceptance |
|---|---|---|---|---|---|---|
| R-02 | Authoritative money is fixed-point, not f64 | `lq-types::Money(Decimal)`, `Price/Qty/Amount = Decimal`; book uses `u64` ticks/lots | **PRESENT** | Fee/slippage config still converted from `f64` bps (`Amount::from_f64_retain`) | M1 | no authoritative f64; conversions bounded |
| R-03 | `cash`, `reserved_cash`, `available_cash()` | no `PaperAccount` / `reserved_cash` anywhere at HEAD | **MISSING** | Cannot display or enforce available funds | M1 | account type + unit tests |
| R-04 | Per-order reservation record | none | **MISSING** | Duplicate/partial release cannot be reconciled | M1 | `Reservation{order_id, remaining, status}` + tests |
| R-05 | Atomic reserve/release in one owner | none | **MISSING** | Race between concurrent BUY orders can over-spend | M1 | serialized account owner + concurrency test |
| R-06 | Reservation invariants (`0 ≤ reserved ≤ cash`, one active per order) | none | **MISSING** | No safety property to prove | M1 | property + boundary tests |
| R-07 | Partial fill consumes reserve, releases excess | none | **MISSING** | Resting BUY could hold wrong collateral | M1 | partial-fill ledger test |
| R-08 | Cancel releases exactly once; duplicate cancel harmless | none | **MISSING** | Leak or double-release risk | M1 | duplicate-cancel test |
| R-09 | Fill/cancel race produces one terminal state + one ledger effect | state machine rejects duplicate fill (`state_machine.rs`), but no ledger | **PARTIAL** | No ledger effect to serialize | M1 | race test at account+order owner |
| R-10 | Overflow / negative / invalid scale fail closed | `Decimal` checked by `Money::from_qty`; no ledger arithmetic | **PARTIAL** | Ledger arithmetic not yet written | M1 | checked ledger ops + tests |
| R-11 | f64 `PaperAccount` attempt | `crates/core/src/state.rs` (working tree), `crates/execution/src/paper.rs` (WT) | **UNSAFE / BROKEN (WT)** | Violates playbook rule; does not compile | M1 | deleted or rewritten with `Decimal` |
| R-12 | Ledger exposed in API state | `StateSummary` has positions/inventory/orders only (`crates/api/src/lib.rs:394`) | **MISSING** | UI cannot show cash/reserved/available | M1/M3 | API fields + tests |

---

## C. Milestone M1 — Unified risk gate and order lifecycle

| ID | Requirement | Evidence | Status | Gap / risk | Target | Acceptance |
|---|---|---|---|---|---|---|
| R-13 | Single pre-trade gate for every path | `RiskEngine::validate_order_at` (`crates/risk/src/engine.rs:109`) | **PARTIAL** | Callable, not mandatory; no capability type | M1 | `ApprovedOrder` created only by gate |
| R-14 | Shape validation (side/type/qty/tick/lot/price) | risk + `InstrumentSpec`; order constructors | **PARTIAL** | Scattered; not one ordered pipeline | M1 | shared `validate_shape` |
| R-15 | Market freshness + crossed-book rejection before dispatch | `check_market` (`engine.rs:257`) exists | **PARTIAL** | Never called on order path; strategy only checks stale indirectly | M1 | gate calls freshness; test proves stale reject |
| R-16 | Worst-case notional + fee with checked math | `validate_order_at` uses `Decimal` | **PARTIAL** | No fee-aware worst case; no reserve integration | M1 | checked worst-case estimate |
| R-17 | Available balance / reserved exposure | none | **MISSING** | Depends on R-03 | M1 | balance check from ledger |
| R-18 | Per-order/per-symbol/venue/account limits | `RiskConfig` limits in `validate_order_at` | **PRESENT** | None material | M1 | existing tests retained |
| R-19 | Position/leverage/drawdown/daily loss/rate limits | risk engine | **PRESENT** | Rate limit global API bucket is separate | M1 | existing tests retained |
| R-20 | Kill switch + venue circuit breaker at dispatch | `set_kill_switch`, `on_venue_reconnecting` | **PRESENT** | Flatten-all absent | M1/M3 | kill tests intact |
| R-21 | Persist accept/reject with reason code | `RiskCode`, `reject_breakdown` | **PARTIAL** | Not persisted to a durable audit log | M1 | decision event persisted |
| R-22 | Token-2022 / mint policy | no token2022/freeze/transfer-hook code | **MISSING** | Solana live token risk unmanaged | M1/M7 | policy + deny tests |
| R-23 | Lifecycle `Created→RiskApproved→Submitted→…` | `OrderStatus` (`crates/types/src/orders.rs:32`) has Created/Submitted/Ack/Partial/Filled/CancelRequested/Cancelled/Rejected/Expired | **PARTIAL** | No `RiskApproved`, `Failed`, `Unknown` | M1 | enum + transition tests |
| R-24 | Timeout after submit ⇒ `Unknown` + reconcile | none | **MISSING** | Blind resubmission risk | M1 | `Unknown` + reconciliation test |
| R-25 | Idempotent cancel/fill | duplicate fill rejected; cancel idempotency only in paper map | **PARTIAL** | No API idempotency key; no CEX path | M1 | idempotency key + duplicate request test |
| R-26 | Reconcile by `client_order_id` | `Order.client_order_id` exists | **PARTIAL** | Field exists; no reconciliation loop | M2 | startup reconcile test |

---

## D. Milestone M1 — CEX L2 paper execution

| ID | Requirement | Evidence | Status | Gap / risk | Target | Acceptance |
|---|---|---|---|---|---|---|
| R-27 | Pure L2 depth sweep (buy asks asc / sell bids desc) | none | **MISSING** | No multi-level execution | M1 | pure function + tests |
| R-28 | Limit-price stop, partial fill, remaining qty | none | **MISSING** | Paper fills fabricate full liquidity | M1 | boundary tests |
| R-29 | Exact VWAP / notional / worst price / slices | none | **MISSING** | Cannot score slippage | M1 | result type + known vectors |
| R-30 | Reject empty/stale/unsynchronized book | book exposes sequence/staleness; no sweep | **PARTIAL** | No simulation result to guard | M1 | stale-book reject test |
| R-31 | Book sequence/timestamp attached to fill | book has `sequence()`; fills omit it | **PARTIAL** | Cannot reject stale simulation | M1 | sequence in fill result |
| R-32 | Market vs marketable-limit vs resting limit | `paper.rs`: market fills at touch±bps; limit rests | **PARTIAL** | No marketable-limit sweep; market ignores depth | M1 | 3-behavior tests |
| R-33 | Paper partial fills | `report_fill` / `apply_fill` | **PRESENT** | External driver only | M1 | integrated with sweep |
| R-34 | Fee/rebate and rounding explicit | `fee_rate_bps`, `slippage_bps` | **PARTIAL** | bps stored as `f64`, converted | M1 | decimal fee config |

---

## E. Milestone M2 — Persistence, replay, vault

| ID | Requirement | Evidence | Status | Gap / risk | Target | Acceptance |
|---|---|---|---|---|---|---|
| R-35 | Event envelope (id/stream/sequence/schema/source) | `lq-sequencer`, `lq-indexer` event types | **PARTIAL** | Not one unified envelope across WAL/execution | M2 | schema version + dedupe tests |
| R-36 | Append-before-ack + CRC + fsync | `crates/sequencer/src/wal.rs` | **PRESENT** | None material | M2 | crash-injection tests |
| R-37 | Snapshot after committed sequence + checksum | sequencer snapshot | **PRESENT** | Verify recovery test coverage | M2 | corrupt-snapshot recovery test |
| R-38 | Replay dedupe/gap/corruption handling | sequencer replay + state hash | **PRESENT** | Confirm 15-min hash equality test | M2 | replay hash test |
| R-39 | Never replay external side effects | sequencer is state-only | **PRESENT** | Solana reconcile exists separately | M2 | documented + tested |
| R-40 | SQLite local journal | no `sqlite` dependency anywhere | **MISSING** | Local-first promise unmet | M2 | SQLite schema + migration |
| R-41 | Startup open-order/position reconciliation | Solana attempt reconciliation only | **PARTIAL** | CEX/paper open orders not reconciled | M2 | reconciliation loop + tests |
| R-42 | Encrypted local vault (Argon2id + AES-256-GCM) | no `argon2`/`aes-gcm` deps | **MISSING** | Key handling unsafe for live | M2 | vault file + tamper tests |
| R-43 | OS keychain unlock | no `keyring` dep | **MISSING** | Manual secret handling only | M2 | keychain integration |
| R-44 | Signer capability, no raw seed to adapter | `SolanaLiveExecutor` owns key; env bootstrap at `live.rs:177–179` | **PARTIAL** | Adapter still bootstraps from env; no vault | M2 | `Signer` trait + vault |
| R-45 | Zero secret telemetry | `Zeroizing` used; no log of key value found | **PARTIAL** | No redaction tests, no scanner | M2 | redaction test + scan |

---

## F. Milestone M2/M3 — Solana simulation and trader UX

| ID | Requirement | Evidence | Status | Gap / risk | Target | Acceptance |
|---|---|---|---|---|---|---|
| R-46 | Pool-family quoting (CP/CLMM/DLMM separate) | market-data models; execution uses Jupiter aggregator | **PARTIAL** | No local family-specific quote for execution | M2 | known-vector tests |
| R-47 | Transaction simulation before signing | no simulate/preflight call | **MISSING** | Live swap may fail on-chain / unexpected | M2 | simulate + fail-closed test |
| R-48 | Min-out, price impact, priority-fee caps | slippage caps in live path; priority fee constants | **PARTIAL** | No preflight max-impact enforcement | M2 | enforced caps + tests |
| R-49 | Geyser monitor | `lq-solana-market-data::geyser`, `/api/v1/solana/mempool` | **PRESENT** | Monitor-only by design | M2 | retained |
| R-50 | Delta hedge | none | **MISSING** | Cross-venue hedging absent | M3+ | strategy + reconciliation |
| R-51 | TWAP | none | **MISSING** | Pro feature absent | M3 | schedule + stale pause tests |
| R-52 | Iceberg | none | **MISSING** | Pro feature absent | M3 | child idempotency tests |
| R-53 | Chase-Limit | none | **MISSING** | Pro feature absent | M3 | collar/throttle tests |
| R-54 | Kill workflow (stop / cancel / flatten distinct) | kill switch only | **PARTIAL** | No cancel-all/flatten-all semantics | M3 | 3 explicit actions + tests |
| R-55 | Canonical state exposes cash/equity/P&L/health | `StateSummary` lacks cash/reserved | **PARTIAL** | UI cannot show account truth | M3 | API fields + UI |
| R-56 | Paper order ticket end-to-end | HEAD has no paper order route; WT broken | **MISSING / BROKEN (WT)** | M3 workflow blocked | M3 | route + ticket + e2e test |
| R-57 | Mode label + stale warning + scorecard | web/TUI exist; no cash/scorecard | **PARTIAL** | Safety UX incomplete | M3 | visual + e2e |
| R-58 | Order preview (notional/fee/slippage/reject) | none | **MISSING** | Trader cannot pre-check | M3 | preview endpoint + UI |

---

## G. Milestone M3/M4 — API, security, cloud account plane

| ID | Requirement | Evidence | Status | Gap / risk | Target | Acceptance |
|---|---|---|---|---|---|---|
| R-59 | Auth required for command endpoints by default | `ApiState.token: None`; auth only if token set (`api/src/lib.rs:41–78,153`) | **UNSAFE** | Public demo may accept commands | M3 | fail closed when exposed |
| R-60 | Safe CORS allowlist | reflects arbitrary origin (`lib.rs:281–308`) | **UNSAFE** | Cross-site command risk | M3 | allowlist config |
| R-61 | Body limits / per-user rate limits / request IDs | global f64 token bucket only | **PARTIAL** | Abuse and tracing gaps | M3 | tower limits + IDs |
| R-62 | API versioning + structured errors | `/api/v1`, JSON `{error}` | **PRESENT** | Error codes not enumerated | M3 | error code enum |
| R-63 | Cloud must not hold exchange/signing secrets | `render.yaml` declares CEX + Solana private keys | **UNSAFE** | Architecture rule violated | M4 | remove from cloud env |
| R-64 | Identity / users / devices | none | **MISSING** | No accounts | M4 | OIDC + tables |
| R-65 | Tenant-scoped rows + authZ/IDOR tests | none | **MISSING** | Cross-tenant risk | M4 | RLS or scoped queries + tests |
| R-66 | Entitlements model | none | **MISSING** | Cannot gate paid features | M4 | feature codes + expiry |
| R-67 | Cloud schema migrations (users/devices/plans/subs/entitlements/webhook/audit) | only trading tables in `persistence/postgres.rs` | **MISSING** | SaaS data model absent | M4 | migrations |
| R-68 | Audit events | none | **MISSING** | No support/forensics trail | M4 | append-only audit |
| R-69 | Local engine works when cloud is down | local engine has no cloud dependency | **PRESENT** | Must remain a constraint | M4 | outage test |
| R-70 | Cloud outage cannot block cancel/flatten | local controls exist; flatten absent | **PARTIAL** | Depends on R-54 | M4 | outage drill |

---

## H. Milestone M5/M6 — Subscriptions, billing, production ops

| ID | Requirement | Evidence | Status | Gap / risk | Target | Acceptance |
|---|---|---|---|---|---|---|
| R-71 | Provider-neutral `BillingProvider` | none | **MISSING** | Vendor lock / unsafe checkout | M5 | trait + mock provider |
| R-72 | Razorpay checkout (server-allowlisted plan) | none | **MISSING** | Cannot charge | M5 | sandbox checkout |
| R-73 | Raw-body webhook signature verification | none | **MISSING** | Forged entitlements | M5 | invalid-signature test |
| R-74 | Durable webhook inbox + idempotent worker | none | **MISSING** | Duplicate/out-of-order events corrupt state | M5 | replay/dup tests |
| R-75 | Renewal / cancel / refund / chargeback transitions | none | **MISSING** | Revenue leakage | M5 | lifecycle tests |
| R-76 | Never grant paid access from redirect | none | **MISSING** | Checkout bypass | M5 | server-derived entitlements |
| R-77 | Managed Postgres production config + backups/PITR | Render Postgres declared; no backup/restore drill | **PARTIAL** | Data-loss risk | M6 | restore drill evidence |
| R-78 | Redis optional, not source of truth | Render Key Value declared | **PARTIAL** | Must document boundary | M6 | usage audit |
| R-79 | Object storage for exports/releases | none | **MISSING** | No export/support bundle path | M6 | bucket + signed URLs |
| R-80 | OpenTelemetry / Sentry / structured logs | Prometheus + tracing only | **PARTIAL** | No error tracking/tracing backend | M6 | OTel/Sentry wiring |
| R-81 | Health live/ready probes | `/healthz`, `/api/v1/health` | **PARTIAL** | No distinct readiness (DB/migrations) | M6 | `/health/ready` |
| R-82 | Staging vs production + immutable image promotion | single `production` env, auto-deploy main | **MISSING** | No safe rollout | M6 | staging + digest promotion |
| R-83 | Secret scan / dependency audit / container scan | CI has none | **MISSING** | Supply-chain risk | M6 | CI jobs + SBOM |
| R-84 | Rollback + incident runbook | docs exist, not exercised | **PARTIAL** | Unproven recovery | M6 | drill record |

---

## I. Milestone M7–M9 — Beta and launch

| ID | Requirement | Evidence | Status | Gap / risk | Target | Acceptance |
|---|---|---|---|---|---|---|
| R-85 | Closed beta cohort + support process | none | **MISSING** | No validated workflow | M7 | cohort report |
| R-86 | No critical/high defects at beta exit | current audit has P0/P1 items | **MISSING** | Not launchable | M7 | defect burn-down |
| R-87 | Signed/checksummed binaries + release manifest | none | **MISSING** | Integrity risk | M8 | artifacts + verify |
| R-88 | SBOM + dependency audit published | none | **MISSING** | Compliance gap | M8 | artifacts |
| R-89 | Legal/privacy/refund/jurisdiction review | none | **MISSING** | Cannot launch commercially | M8 | sign-off |
| R-90 | Status page + changelog + support rota | none | **MISSING** | Ops gap | M8 | published |
| R-91 | SLOs measured (cloud API, webhooks) | none | **MISSING** | No reliability claim allowed | M9 | measured dashboards |
| R-92 | Gradual rollout + 30-day hardening | none | **MISSING** | Launch risk | M9 | rollout record |
| R-93 | Live CEX trading | explicitly planned, not wired | **MISSING** | Must stay disabled | post-M9 | separate approval |
| R-94 | Solana live remains opt-in and fail-closed | `engine.rs:153–178`; `live.rs` | **PRESENT** | Keep as-is | ongoing | regression test |
| R-95 | Mainnet-verified Solana execution | README says not verified | **PARTIAL** | Do not claim readiness | post-M9 | mainnet evidence |

---

## J. Counts by status

99 requirement rows (primary status; rows with combined statuses are counted by
their first status):

| Status | Count |
|---|---|
| PRESENT | 16 |
| PARTIAL | 32 |
| MISSING | 46 |
| UNSAFE | 4 |
| BROKEN | 1 |

> Combined-status rows: R-11 `UNSAFE / BROKEN (WT)`, R-56
> `MISSING / BROKEN (WT)`. The point is directional: the core plumbing is real,
> but the safety, ledger, lifecycle, security and SaaS layers are the work.

---

## K. Top blockers extracted from this matrix

1. R-01d / R-11 — broken f64 working tree.
2. R-03–R-10 — no ledger or reservations.
3. R-13–R-15 — no mandatory risk gate / stale check on dispatch.
4. R-23–R-25 — lifecycle cannot represent unknown outcomes.
5. R-63 — cloud holds signing/exchange secrets.
6. R-64–R-76 — no commercial/account plane.

See `docs/roadmap/BLOCKERS.md` for owners, unblock actions and target weeks.
