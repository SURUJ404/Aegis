# AEGIS Blockers

- **As of:** 2026-12-08 (Week 2 / M1 in progress)
- **Baseline:** `98ff5ef`; Week 2 work on `main`
- **Rule:** a blocker is something that prevents verified progress, not merely a
  missing feature. Feature gaps live in `docs/audit/FEATURE_GAP_MATRIX.md`.

---

## 1. Top five blockers

### B-01 — Broken, uncommitted working tree (P0, immediate)

**Status:** ✅ CLOSED — Week 1 close
**Target:** Week 1 close
**Owner:** Human owner + engineering

**Resolution:** the broken attempt was preserved on branch
`wip/paper-ledger-attempt-20261208` (commit `a694e78`, do not merge). `main` was
restored to the green baseline and Week 2 rebuilt the ledger correctly with
`Decimal`. `cargo check`, clippy, tests and web build are green on `main`.

**Evidence**

- `cargo check` fails: `error[E0432]: unresolved import state::EngineState` at
  `crates/core/src/lib.rs:23`.
- `web/npm run build` fails: `TS2305` — `PaperOrderRequest`,
  `PaperOrderResponse`, `PaperOrderError` are imported by
  `web/src/components/Controls.tsx:4` but not exported by `web/src/api.ts`.
- `crates/core/src/state.rs` has its entire `EngineState` implementation
  commented out and appends a new `PaperAccount` with `f64` fields.
- `crates/risk/src/engine.rs` is largely commented out and ends with a fragment
  that references undefined variables (`state`, `order`, `market_ask`,
  `fee_rate`, `account`).
- `crates/execution/src/paper.rs` imports `lq_core::state::PaperAccount`, which
  no longer exists through the compiled path.

**Impact**

- No trustworthy build baseline for any implementation.
- The f64 account violates the playbook's non-negotiable money rule.
- Committing it would hide a regression and contaminate Week 2.

**Unblock options**

| Option | Description | Recommendation |
|---|---|---|
| A | Preserve the diff on a named branch/stash; restore `main` to `98ff5ef`; rebuild the ledger correctly in Week 2 | **Recommended** |
| B | Repair the current branch (restore `EngineState`/`RiskEngine`, rewrite `PaperAccount` with `Decimal`, add web types) | Acceptable but riskier; large unreviewed diff |
| C | Discard the working-tree changes | Only with explicit human approval; may lose user work |

**Acceptance to close**

- [ ] `git status` is clean or the work is safely preserved on a branch/stash.
- [ ] `cargo check --workspace --all-targets` passes.
- [ ] `web/npm run build` passes.
- [ ] No commented-out core modules.
- [ ] No f64 in authoritative account fields.

---

### B-02 — No authoritative ledger or reserved funds (P0)

**Status:** ✅ CLOSED — Week 2
**Target:** Week 2 (M1)
**Owner:** Engineering

**Resolution:** `lq-core` now has `PaperAccount` with `Decimal` cash,
`reserved_cash`, `fees_paid`, and order-ID keyed reservations. Reserve, release,
partial consume and fill cash flow are checked and covered by 15 tests. See
`WEEKLY_PROGRESS.md` Week 2 for evidence.

**Original evidence (before Week 2)**

- No `PaperAccount`, `reserved_cash`, `reserve_cash`, `available_cash` or
  reservation record anywhere at HEAD.
- `StateSummary` (`crates/api/src/lib.rs:394`) exposes positions, inventory,
  orders and market state, but no cash/reserved/available/equity.
- Paper fills adjust venue-internal positions but there is no account ledger.

**Impact (before fix)**

- Resting BUY orders can reuse funds (double-spend) once manual/limit orders
  exist.
- Demo cannot show authoritative cash, reserved, available or equity.
- Risk cannot check affordability against a real ledger.
- Blocks L2 integration, API state, persistence and UX.

**What was done**

Implement TD-002/TD-003: `Decimal` account, per-order reservations, single
owner, invariant/race tests.

**Acceptance**

- [ ] `0 ≤ reserved ≤ cash`; one active reservation per order.
- [ ] Duplicate release harmless; partial fill consumes/releases exactly once.
- [ ] Concurrent BUY test cannot over-reserve.
- [ ] No f64 authoritative field.
- [ ] Full tests/clippy green.

---

### B-03 — Risk gate is bypassable; stale check not on dispatch (P0)

**Status:** ✅ CLOSED — Week 3
**Target:** Week 3 (M1)
**Owner:** Engineering

**Resolution:** `ApprovedOrder` is mintable only by `RiskEngine::approve_order_at`
(`crates/risk/src/approval.rs`), and `ExecutionVenue::place_order` now requires
`&ApprovedOrder` (`crates/execution/src/venue.rs`). Raw `&mut Order` dispatch no
longer exists. The gate runs `check_market_at` first (stale flag/regime/age and
crossed book) and then order limits, applying `Reduce` before minting the
capability. Both production paths (trading engine and backtest) were migrated
and refuse to submit when no market state exists. See `WEEKLY_PROGRESS.md`
Week 3 for evidence.

**Original evidence (before Week 3)**

- `RiskEngine::validate_order_at` existed, but any caller could skip it; no
  `ApprovedOrder` capability.
- `check_market` existed but was not called on the order path.
- Venues accepted a raw `&mut Order`.

**Impact (before fix)**

- A new API/TUI/strategy route could submit during stale or crossed markets.
- The playbook's central safety property ("every order passes the same gate") was
  not enforced.

**What was done**

Implemented TD-004: capability type, mandatory freshness/crossed check, migrated
dispatch chokepoints, and tests proving the states and rejection paths.

**Acceptance**

- [x] Venue cannot be called without an approved capability (compile-time
  signature).
- [x] Stale/crossed-market order is rejected before dispatch.
- [x] Kill switch and venue circuit breaker are checked inside the same gate.
- [x] Tests cover strategy/venue and backtest paths; the paper API route (W5)
  must reuse this capability because the venue signature requires it.

---

### B-04 — Cloud holds exchange and signing secrets (P0 security)

**Status:** OPEN — planned Week 4
**Target:** Week 4 (with security slice)
**Owner:** Engineering + owner

**Evidence**

`render.yaml` declares on the hosted service:

- `AEGIS_CEX_API_KEY`, `AEGIS_CEX_SECRET_KEY`, `AEGIS_CEX_PASSPHRASE`
- `AEGIS_SOLANA_PRIVATE_KEY`
- `AEGIS_SOLANA_JUPITER_API_KEY`
- `AEGIS_SOLANA_GEYSER_TOKEN`

**Impact**

Direct violation of the playbook rule that cloud must never hold exchange
secrets or signing keys. A platform compromise or crash dump can expose funds.

**Unblock action**

Remove secret-bearing env names from `render.yaml`; make the hosted service
explicitly paper-only; move signing to the local vault (Week 7). Add a CI check
that fails on secret names in deploy config.

**Acceptance**

- [ ] `render.yaml` has no private/secret key env names.
- [ ] Cloud deploy is paper-only and documented as such.
- [ ] Secret scan passes.
- [ ] No cloud table stores signing material.

---

### B-05 — No SaaS account plane, entitlements or billing (P0 commercial)

**Status:** OPEN — planned Weeks 9–10
**Target:** Weeks 9–10 (M4/M5)
**Owner:** Engineering + product

**Evidence**

- No `app_users`, `devices`, `subscription_plans`, `subscriptions`,
  `entitlements`, `payment_webhook_inbox`, `audit_events` or tenant code.
- Postgres schema only has trading tables (`crates/persistence/src/postgres.rs`).
- No identity provider, billing provider, object storage or OTel/Sentry.

**Impact**

- No subscription business can launch.
- Building billing before tenancy would create cross-tenant vulnerabilities.
- M4–M6 are greenfield and therefore schedule-critical.

**Unblock action**

Follow the Build-to-Launch order: account plane first (Week 9), then
entitlements, then Razorpay sandbox billing (Week 10). Add tenant isolation and
webhook idempotency tests.

**Acceptance**

- [ ] Tenant-scoped schema + authZ/IDOR tests pass.
- [ ] Entitlements are server-derived.
- [ ] Duplicate/out-of-order webhook tests pass.
- [ ] Local engine works with cloud offline.

---

## 2. Secondary blockers / risks

| ID | Item | Impact | Target |
|---|---|---|---|
| B-06 | No `Unknown`/`Failed` order states or reconciliation | Timeout ambiguity / double submit | W3 |
| B-07 | No L2 depth sweep | Misleading paper P&L | W4 |
| B-08 | No SQLite/local journal | Local-first promise unmet | W6 |
| B-09 | No vault/keychain | Live expansion unsafe | W7 |
| B-10 | No tx simulation / Token-2022 policy | Solana live unsafe | W8 |
| B-11 | No kill cancel-all/flatten-all | Operator cannot fully de-risk | W8 |
| B-12 | No staging/rollback; auto-deploy main | Production regression risk | W11 |
| B-13 | No CI secret/dependency/container scans | Supply-chain risk | W11 |
| B-14 | No restore drill | Data-loss risk unquantified | W11 |
| B-15 | Advanced algos absent | Pro feature gap | Post-W12 |

---

## 3. Blocked vs not blocked

**Not externally blocked.** All required work can proceed locally once B-01 is
decided. No paid provider account is required until Week 10 (Razorpay sandbox).

**Blocked on human decisions:**

- B-01 disposition (branch vs repair vs discard).
- Approval of the 12-week scope and deferrals.
- Confirmation that cloud is paper-only.
- Launch geography/identity/pricing by Week 9.

---

## 4. Blocker review cadence

- Review at the start and end of every week.
- A blocker is closed only with the listed acceptance evidence, not because code
  was written.
- Any new P0 blocker stops the current workstream and is added here immediately.
