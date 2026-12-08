# AEGIS Weekly Progress Log

- **Last updated:** 2026-12-08
- **Baseline commit:** `98ff5ef` (Week 1 audit), `ff91691` (Week 1 docs)
- **Current milestone:** M1 — Trading core (ledger foundation complete)
- **Overall status:** Week 1 closed. Week 2 ledger foundation complete and verified.
  Dirty working tree preserved on `wip/paper-ledger-attempt-20261208`; `main`
  restored to a green baseline.

---

## Week 1 — M0 Audit and baseline

**Dates:** 2026-12-08
**Owner:** Engineering agent (audit only)
**Source changes:** none (documentation only)

### Objective

Establish a truthful baseline against committed HEAD, classify every playbook
requirement, and produce the Week 1 audit and planning artifacts before any
Week 2 implementation.

### Completed

- [x] Read both supplied playbooks in full:
  - `AEGIS_Copilot_Engineering_Upgrade_Playbook.pdf`
  - `AEGIS_Build_to_Launch_and_Subscriptions_Playbook.pdf`
- [x] Created isolated worktree at `98ff5ef` to avoid the dirty working tree.
- [x] Ran and recorded baseline:
  - [x] `cargo fmt --all -- --check` — clean
  - [x] `cargo clippy --workspace --all-targets -- -D warnings` — clean (exit 0)
  - [x] `cargo test --workspace --locked` — **399 passed, 0 failed, 1 ignored, 77 binaries**
  - [x] `web/npm ci && npm run build` — pass
- [x] Inspected workspace: 35 members (25 crates + 10 apps), 408 test attributes.
- [x] Inspected ledger, risk, execution, orderbook, API, persistence, Solana live,
  deployment and CI code paths.
- [x] Recorded working-tree failures:
  - [x] `cargo check` — `E0432` unresolved `state::EngineState`
  - [x] `web build` — `TS2305` missing `PaperOrder*` exports
- [x] Produced audit set:
  - [x] `docs/audit/REPOSITORY_AUDIT.md`
  - [x] `docs/audit/FEATURE_GAP_MATRIX.md`
  - [x] `docs/audit/ARCHITECTURE_MAP.md`
  - [x] `docs/audit/SECURITY_FINDINGS.md`
- [x] Produced roadmap/PM set:
  - [x] `docs/roadmap/MASTER_ROADMAP.md`
  - [x] `docs/roadmap/WEEKLY_PROGRESS.md`
  - [x] `docs/roadmap/IMPLEMENTATION_STATUS.md`
  - [x] `docs/roadmap/TECHNICAL_DECISIONS.md`
  - [x] `docs/roadmap/BLOCKERS.md`
  - [x] `docs/roadmap/RELEASE_CHECKLIST.md`
- [x] Identified top five blockers and a 12-week schedule.
- [x] Confirmed live trading remains opt-in and disabled by default; no live
  trading was enabled or exercised.

### Evidence

| Artifact | Purpose |
|---|---|
| `baseline_check.log` | fmt baseline |
| `baseline_clippy_head.log` | clippy baseline (clean, exit 0) |
| `baseline_test_head.log` | 399/0/1 across 77 binaries |
| `docs/audit/*` | requirement status + security + architecture |
| `docs/roadmap/*` | plan, status, decisions, blockers, checklist |

### Key findings

1. Committed HEAD is green and test-rich; it is a valid base.
2. The working tree is not. It contains a partially implemented f64
   `PaperAccount`, with `EngineState` and `RiskEngine` commented out, and a web
   ticket importing types that do not exist. It must not be committed as-is.
3. There is **no ledger or reserved cash** at HEAD. This is the critical path.
4. Risk exists but is not a mandatory capability gate; stale checks are not on
   the dispatch path.
5. Paper execution has no L2 depth sweep; market orders fill at touch ± bps.
6. Order lifecycle cannot represent `Unknown`/`Failed`; no reconciliation.
7. No vault/keychain; Solana key comes from `AEGIS_SOLANA_PRIVATE_KEY`.
8. `render.yaml` declares exchange and Solana secrets on the hosted service,
   violating the playbook's cloud boundary.
9. No SaaS account, entitlement or billing layer exists.

### Blockers at Week 1 close

| ID | Blocker | Status |
|---|---|---|
| B-01 | Dirty working tree does not compile | **OPEN — needs decision** |
| B-02 | No authoritative ledger/reservations | OPEN — planned W2 |
| B-03 | Risk gate not mandatory / stale not enforced | OPEN — planned W3 |
| B-04 | Cloud secret boundary violated by `render.yaml` | OPEN — planned W4 |
| B-05 | No SaaS account/billing plane | OPEN — planned W9–W10 |

See `docs/roadmap/BLOCKERS.md` for details.

### Decisions requested from the human owner

1. **How to handle the dirty working tree** (B-01). **RESOLVED:** the work was
   preserved on branch `wip/paper-ledger-attempt-20261208` (commit `a694e78`);
   `main` was restored to the green baseline. Do not merge that branch.
2. Approve the 12-week scope, including the explicit deferral of live CEX,
   mainnet Solana approval, and advanced algos. **Approved for execution.**
3. Confirm the cloud deployment is paper-only until the vault/signing work is
   complete (SECURITY F-01). **Accepted as a constraint; fix scheduled Week 4.**
4. Defer or confirm launch geography, identity provider, pricing and sync scope
   (needed by Week 9). **Deferred.**

### Next week (Week 2) plan — pending approval

1. Resolve B-01 without losing user work.
2. Implement the authoritative account + per-order reservations using `Decimal`.
3. Add invariant, boundary and concurrency tests.
4. Remove the f64 `PaperAccount` attempt.
5. Re-run fmt, clippy, full tests and web build.
6. Report exact files changed and evidence; do not touch live adapters.

### Week 2 definition of done

- [ ] Clean baseline branch with no commented-out modules.
- [ ] Account + reservation types compile and are tested.
- [ ] No authoritative `f64`.
- [ ] All workspace tests, clippy and web build green.
- [ ] No live path changed.

---

## Week 2 — M1 Ledger foundation

**Status:** ✅ COMPLETE
**Dates:** 2026-12-08
**Source changes:** `crates/core/src/state.rs`, `crates/core/src/lib.rs`

### Objective

Introduce the authoritative `Decimal` account and per-order reservations without
using f64 and without touching live execution.

### Completed

- [x] Preserved the broken working tree on `wip/paper-ledger-attempt-20261208`
  (commit `a694e78`) and restored `main` to the green baseline.
- [x] Added `PaperAccount` with `initial_balance`, `cash`, `reserved_cash`,
  `fees_paid`, and order-ID keyed reservations.
- [x] Added `Reservation` / `ReservationStatus`.
- [x] Added checked `reserve_cash`, `release_reserved_cash`,
  `consume_reserved_cash`, and `apply_fill`.
- [x] Added `available_cash()`, `active_reservations()`, and `reserved_total()`
  invariant helper.
- [x] Added `PaperAccountSnapshot` for API/UI consumers.
- [x] Wired the account and demo flag into `EngineState` with
  `seed_paper_account`, `paper_account_snapshot`, `is_demo_mode`,
  `set_demo_mode`.
- [x] Exported the ledger types from `lq-core`.
- [x] Added 15 ledger tests, including concurrency, duplicate release, partial
  fill, invalid amounts and overflow.

### Evidence

| Command | Result |
|---|---|
| `cargo fmt --all -- --check` | PASS |
| `cargo clippy --workspace --all-targets -- -D warnings` | PASS (exit 0) |
| `cargo test -p lq-core` | 30 passed, 0 failed, 1 ignored doc-test |
| `cargo test --workspace --locked` | **414 passed, 0 failed, 1 ignored, 77 binaries** |
| `web && npm run build` | PASS |

### Invariants now covered by tests

- `reserved_cash == sum(active reservation.remaining)`.
- Exact available balance can be reserved; one quote atom more fails.
- Duplicate reserve is rejected; duplicate release is harmless.
- Partial consume reduces reserve; remaining release returns the excess.
- Full consume marks the reservation `Consumed`.
- Concurrent BUY reservations cannot overdraw.
- Zero/negative amounts fail closed.
- BUY fill cannot overspend cash; SELL overflow fails safely.

### Live-trading impact

- No live path changed.
- No exchange/Solana adapter touched.
- Live trading remains disabled by default.

### Next week (Week 3)

Unified pre-trade risk gate (`ApprovedOrder` capability), stale/crossed market
rejection before dispatch, `RiskApproved`/`Failed`/`Unknown` order states, and
idempotency keys.

---

## Week 3 — M1 Risk gate and lifecycle

**Status:** NOT STARTED

---

## Week 4 — M1 L2 sweep, paper execution, security slice

**Status:** NOT STARTED

---

## Week 5 — M2/M3 Canonical state, API, paper ticket

**Status:** NOT STARTED

---

## Week 6 — M2 Persistence, replay, reconciliation

**Status:** NOT STARTED

---

## Week 7 — M2 Vault and signer boundary

**Status:** NOT STARTED

---

## Week 8 — M2/M3 Solana safety and kill workflow

**Status:** NOT STARTED

---

## Week 9 — M4 Cloud account plane

**Status:** NOT STARTED

---

## Week 10 — M5 Billing sandbox

**Status:** NOT STARTED

---

## Week 11 — M6/M7 Ops and closed beta

**Status:** NOT STARTED

---

## Week 12 — M7/M8 Beta exit and launch candidate

**Status:** NOT STARTED

---

## Reporting template (use every week)

```markdown
## Week N — <milestone>

### Objective
### Completed (with evidence)
### Tests and commands
- command:
- result:
### Files changed
### Blockers
### Decisions needed
### Next week
### Live-trading impact
- [ ] No live path changed
- [ ] Live path changed with explicit approval (not allowed in this plan)
```
