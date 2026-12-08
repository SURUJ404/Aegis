# AEGIS Master Roadmap (12 Weeks)

- **Plan date:** 2026-12-08
- **Baseline:** `98ff5ef`
- **Planning rule:** safety and correctness before monetization; no live trading
  enablement in this 12-week plan.
- **Companion docs:** `docs/roadmap/BLOCKERS.md`,
  `docs/roadmap/IMPLEMENTATION_STATUS.md`, `docs/roadmap/WEEKLY_PROGRESS.md`,
  `docs/roadmap/TECHNICAL_DECISIONS.md`, `docs/roadmap/RELEASE_CHECKLIST.md`.

---

## 1. Honest scope statement

Twelve weeks is enough to deliver a **verified paper-trading product with a
cloud account/subscription sandbox and beta readiness**. It is **not** enough to
deliver public launch, live CEX trading, mainnet-verified Solana execution, or a
full advanced-algorithm suite. Those remain explicitly out of scope for this
plan.

| In scope by Week 12 | Out of scope (post-Week 12) |
|---|---|
| Authoritative ledger + reservations | Live CEX adapters |
| Mandatory risk gate + lifecycle + idempotency | Mainnet Solana execution approval |
| L2 depth-sweep paper fills | TWAP / Iceberg / Chase-Limit (stretch only) |
| Canonical API state + working paper ticket | Delta hedge |
| Local SQLite journal + replay + reconciliation | Public launch marketing/scale |
| Encrypted vault + signer boundary | Multi-region / HA |
| Solana simulation + Token-2022 policy | 24/7 hosted execution service |
| Cloud account plane + entitlements | Transaction-linked fees |
| Razorpay sandbox billing + webhook inbox | Live payment rollout without legal review |
| Staging, scans, backups, release artifacts | |
| Closed beta + launch candidate | |

If the team wants advanced algos in the 12 weeks, something safety-critical must
be removed. The recommendation is to keep the safety work.

---

## 2. Milestone map

| Milestone | Name | Weeks | Exit gate |
|---|---|---|---|
| **M0** | Audit and baseline | W1 | This audit set approved; broken working tree disposition decided |
| **M1** | Trading core correctness | W2–W4 | Ledger invariants, risk gate, lifecycle, L2/paper tests pass |
| **M2** | Local reliability and signing | W5–W7 | SQLite/replay crash tests, vault tamper tests, reconciliation |
| **M3** | Trader UX | W5–W8 | Paper workflow end-to-end without developer tools |
| **M4** | Cloud account plane | W9 | Tenant isolation, authZ, audit, cloud-outage behavior proven |
| **M5** | Subscriptions and billing | W10 | Sandbox checkout + duplicate/out-of-order webhook tests |
| **M6** | Production ops | W11 | Restore drill, scans, staging promotion, alerts |
| **M7** | Closed beta | W11–W12 | No unresolved critical/high defects; cohort test plan complete |
| **M8** | Launch candidate | W12 | Release gates signed; live still separately gated |
| **M9** | Public launch + 30d | After W12 | SLOs measured; rollback exercised |

---

## 3. Week-by-week plan

### Week 1 — M0 Audit and baseline (COMPLETE)

**Objective:** establish truth; do not code against assumptions.

**Deliverables**

- `docs/audit/REPOSITORY_AUDIT.md`
- `docs/audit/FEATURE_GAP_MATRIX.md`
- `docs/audit/ARCHITECTURE_MAP.md`
- `docs/audit/SECURITY_FINDINGS.md`
- Six roadmap/PM files (this set)

**Evidence**

- Baseline fmt/clippy/tests/web all green (399 passed / 0 failed / 1 ignored).
- Working tree recorded as broken (`E0432`, `TS2305`).

**Exit gate:** audit reviewed; decision recorded on the dirty working tree
(stash, revert, or rebuild behind a branch).

**Human decisions needed:** approve audit scope; approve handling of uncommitted
work; confirm launch geography/pricing in principle (can be deferred).

---

### Week 2 — M1 Ledger foundation

**Objective:** introduce the authoritative account and per-order reservations
using the existing `Decimal` convention.

**Work**

1. Define account/ledger types in the existing core crate (no new parallel
   subsystem):
   - `cash`, `reserved_cash`, `realized_pnl`, `fees_paid`
   - `available_cash()`
   - `Reservation { order_id, asset, original, remaining, status }`
2. Implement `reserve(order_id, amount)`, `release(order_id)`,
   `consume(order_id, filled_notional)`, `release_excess(order_id)`.
3. Serialize mutations through the existing state owner; keep API reads
   projection-only.
4. Reject/forbid f64 in authoritative paths; remove the working-tree f64
   `PaperAccount`.
5. Tests: exact balance, one-atom-over fails, two concurrent BUYs cannot
   over-reserve, duplicate release harmless, partial fill consumes/releases,
   cancel/fill race, overflow/negative.

**Acceptance**

- Ledger unit + property tests pass.
- `cargo fmt`, `clippy -D warnings`, full workspace tests pass.
- No `f64` field in ledger/account types.

**Dependencies:** B-01 resolved.

---

### Week 3 — M1 Unified risk gate and order lifecycle

**Objective:** make risk a mandatory capability boundary and make uncertainty
representable.

**Work**

1. Add `ApprovedOrder` (or equivalent capability) constructible only inside the
   risk gate; venues accept only the capability.
2. Consolidate validation order: shape → freshness/sequence → worst-case
   notional/fee → available balance/reserve → exposure/position/leverage/
   drawdown/daily loss/rate → kill switch/circuit breaker.
3. Call market freshness (`check_market`) before every dispatch; reject crossed
   books.
4. Extend `OrderStatus` with `RiskApproved`, `Failed`, `Unknown`; update the
   state machine and transition tests.
5. Post-submit timeout ⇒ `Unknown`; reconcile by `client_order_id`; never blind
   resubmit.
6. Add API idempotency keys for order/cancel commands.
7. Route the strategy path and any new paper path through the same gate.
8. Tests: bypass attempt cannot construct a capability; stale reject; timeout →
   Unknown; duplicate request idempotent; cancel/fill race.

**Acceptance**

- No venue call can be reached without a capability (compile-time or single
  dispatch chokepoint).
- Stale-market order test fails closed.
- Lifecycle tests pass for unknown/timeout/reconcile.

**Dependencies:** Week 2 ledger.

---

### Week 4 — M1 L2 sweep and paper execution

**Objective:** realistic depth-aware fills and partial fills.

**Work**

1. Pure `simulate_l2_sweep(side, target_qty, limit, book)`:
   - buy consumes asks ascending; sell consumes bids descending;
   - stop at limit; return filled/remaining/slices/VWAP/worst/notional/sequence;
   - checked arithmetic; reject empty/stale/unsynchronized book.
2. Integrate into paper venue:
   - market order sweeps depth;
   - marketable limit sweeps up to limit then rests remainder;
   - non-marketable limit rests;
   - partial fill consumption updates reservations from Week 2.
3. Attach book sequence/timestamp to the fill result.
4. Replace `f64` bps config conversion with decimal-safe handling.
5. Tests: single level, multi-level VWAP, insufficient depth, buy limit below
   next ask, sell limit above next bid, empty/stale book, bad tick/lot/overflow.

**Acceptance**

- Sweep test matrix green; paper integration test shows partial fill + correct
  reservation consumption.
- Paper P&L reflects multi-level slippage.

**Dependencies:** Weeks 2–3.

**Security slice (same week):** remove secret env vars from `render.yaml`;
fail-closed auth on non-loopback bind; CORS allowlist; protect `/metrics`
(SECURITY F-01/02/03/07).

---

### Week 5 — M2/M3 Canonical state, API, paper ticket

**Objective:** one state owner, working paper order workflow.

**Work**

1. Extend API state with canonical `mode`, `cash`, `reserved_cash`,
   `available_cash`, `equity`, `pnl`, feed health, last sequence.
2. Add paper-only `POST /api/v1/paper/order` and `/paper/cancel` with:
   auth, schema validation, body limit, idempotency key, structured errors.
3. Wire the React ticket to those endpoints; fix the `PaperOrder*` types.
4. Show mode label, stale warning, order preview (notional/fee/slippage/risk
   rejection), and execution scorecard.
5. Add e2e: place market order with partial fill, cancel resting order, see
   updated cash/reserved.
6. TUI: surface cash/reserved and stale state.

**Acceptance**

- A trader can complete a paper trade from the web UI without developer tools.
- API state is the single source; no shadow account.

**Dependencies:** Weeks 2–4.

---

### Week 6 — M2 Local persistence, replay, reconciliation

**Objective:** survive restart and prove determinism.

**Work**

1. Add SQLite local journal for account/order/ledger events (schema + migration).
2. Keep WAL as the hot append log; snapshot after committed sequence with
   checksum and schema version.
3. Startup: load snapshot, replay tail, reconcile open orders/positions; never
   replay external side effects.
4. Crash-injection tests: crash after WAL append before response; crash during
   snapshot; duplicate/out-of-order events; 15-minute replay hash equality.
5. Document recovery and corruption handling.

**Acceptance**

- Restart produces one accepted command, not duplicates.
- Replay hash equality test passes.
- Corrupt snapshot falls back to previous valid snapshot.

**Dependencies:** Week 2 ledger; Week 3 lifecycle.

---

### Week 7 — M2 Vault and signer boundary

**Objective:** remove raw signing keys from the default path.

**Work**

1. Encrypted vault file under `~/.aegis/`, versioned header.
2. Argon2id derivation + unique salt; AES-256-GCM + fresh nonce; authenticated
   metadata.
3. OS keychain unlock where available; secure manual fallback.
4. `Signer` trait; execution receives a capability, not seed bytes.
5. Separate read-only market mode from signing mode; explicit live confirmation.
6. Tests: wrong password, tampered header, truncated ciphertext, nonce
   uniqueness, secret redaction.
7. Remove `AEGIS_SOLANA_PRIVATE_KEY` as the default production path; keep it only
   as an explicit local test escape hatch if required.

**Acceptance**

- Vault tests pass; no secret in logs/telemetry/API.
- Independent review scheduled before any live use.

**Dependencies:** Week 6 storage.

---

### Week 8 — M2/M3 Solana safety and operator controls

**Objective:** make the narrow Solana path safer and complete the kill workflow.

**Work**

1. Transaction simulation before signing; fail closed on simulation error.
2. Enforce min-out, max price impact, compute-budget and priority-fee caps.
3. Token-2022/mint policy: owner, decimals, freeze authority, transfer hooks,
   permanent delegate, default account state, transfer fees; deny/allow policy.
4. Reject stale quotes by slot.
5. Kill workflow: three explicit actions — stop new orders, cancel open orders,
   flatten positions — with confirmation and visible scope.
6. Internal alpha with 2–5 testers on the paper workflow.

**Acceptance**

- Simulation-failure and token-policy tests pass.
- Kill actions are distinct and audited.
- Internal alpha notes recorded.

**Dependencies:** Week 3 lifecycle; Week 7 signer.

---

### Week 9 — M4 Cloud account plane

**Objective:** identity, devices, entitlements, tenant isolation.

**Work**

1. Managed Postgres schema: `app_users`, `devices`, `subscription_plans`,
   `subscriptions`, `entitlements`, `payment_webhook_inbox`, `audit_events`
   (contract from the Build-to-Launch playbook).
2. Identity integration (mature OIDC provider); email verification, sessions,
   device revocation.
3. Tenant-scoped queries + optional RLS; authorization tests including IDOR.
4. Entitlements API: server-derived feature grants and expiry.
5. Audit events for account/admin actions.
6. Prove local engine works with cloud unavailable; cloud cannot block local
   cancel/kill.

**Acceptance**

- Cross-tenant access tests fail closed.
- Cloud-outage test shows local paper workflow unaffected.
- No exchange/signing secrets in cloud tables.

**Dependencies:** Week 5 API; independent of trading hot path.

---

### Week 10 — M5 Billing sandbox

**Objective:** provider-neutral subscriptions with idempotent webhooks.

**Work**

1. `BillingProvider` trait; Razorpay implementation in test mode (first market),
   mock provider for CI.
2. `POST /v1/billing/checkout` with server-allowlisted plan.
3. `POST /v1/billing/webhooks/{provider}`: raw-body signature verification →
   durable inbox with unique `(provider,event_id)` → ack → worker.
4. Worker: idempotent processing, authoritative subscription fetch, entitlement
   transitions, retries, dead-letter visibility.
5. Cancel/renewal failure/refund/chargeback transitions; grace period.
6. Tests: invalid signature, duplicate, out-of-order, replayed events; never
   grant access from a browser redirect.

**Acceptance**

- Sandbox lifecycle tests pass.
- Entitlements are server-derived only.
- Webhook backlog/failures visible to operators.

**Dependencies:** Week 9 account plane.

---

### Week 11 — M6/M7 Production ops and beta start

**Objective:** operate safely and start closed beta.

**Work**

1. Staging environment; promote the same immutable image digest to production.
2. CI adds secret scan, `cargo audit`/`cargo deny`, `npm audit`, container scan,
   SBOM, checksums, signed release manifest.
3. Managed Postgres backups/PITR; restore drill with recorded RPO/RTO.
4. OpenTelemetry/Sentry with secret scrubbing; request IDs; readiness probe.
5. Redis boundary documented as cache only.
6. Closed beta: 10–25 traders, paper-first; support rota and incident runbook.
7. Fix all critical/high defects found by beta.

**Acceptance**

- Restore drill evidence; scans green; staging→prod promotion demonstrated.
- Beta starts with no unresolved critical/high defects.

**Dependencies:** Weeks 9–10.

---

### Week 12 — M7/M8 Beta exit and launch candidate

**Objective:** prove the product and assemble the release gate.

**Work**

1. Beta review: activation, time-to-value, crashes, reconciliation errors,
   support load.
2. Burn down remaining high defects; document accepted risks.
3. Release artifacts: per-target builds, SHA-256 manifest, SBOM, install/upgrade
   test on supported OSes.
4. Legal/privacy/refund/jurisdiction review package.
5. Launch checklist review (`RELEASE_CHECKLIST.md`); live trading remains
   separately gated and disabled.
6. Public launch decision (not automatic).

**Acceptance**

- Launch candidate signed off by engineering, security and product.
- No live execution enabled.
- Public launch / M9 explicitly deferred until evidence exists.

**Dependencies:** Week 11.

---

## 4. Post-Week-12 backlog (explicitly deferred)

| Item | Why deferred |
|---|---|
| Live CEX adapters | Requires separate approval, venue certification, reconciliation |
| Mainnet Solana approval | Requires independent review, simulation evidence, operator drills |
| TWAP / Iceberg / Chase-Limit | P3; safety work first; can be a paid differentiator later |
| Delta hedge | Cross-venue complexity; needs stable core |
| Public launch + 30-day hardening | Needs measured SLOs and support capacity |
| Transaction-linked fees | Legal/tax/conflict review required |

---

## 5. Milestone exit gates (summary)

| Gate | Required evidence |
|---|---|
| Merge | fmt, clippy, tests, web build, no new critical/high security finding |
| Ledger | invariant/property/race tests, no f64 authoritative fields |
| Risk | capability-only dispatch, stale reject test |
| Execution | partial fill/cancel/fill race/timeout Unknown/idempotency |
| Persistence | crash injection, replay hash, corrupt snapshot recovery |
| Signing | vault tamper/wrong password/nonce/redaction tests + review |
| UX | end-to-end paper trade + scorecard |
| Cloud | tenant isolation, authZ, audit, outage behavior |
| Billing | signature, duplicate, out-of-order, refund tests |
| Ops | restore drill, scans, staging promotion, rollback |
| Beta | no unresolved critical/high defects |
| Launch candidate | signed artifacts, checksums, SBOM, legal package |
| Live | separate explicit human approval; not part of this plan |

---

## 6. Dependencies and critical path

```
W1 audit
  └─ W2 ledger ─ W3 risk/lifecycle ─ W4 L2/paper ─ W5 API/UI
        └─ W6 persistence ─ W7 vault ─ W8 Solana safety/kill
  └─ W9 account plane ─ W10 billing
  └─ W11 ops/beta ─ W12 launch candidate
```

- Ledger is the critical path: risk, L2, API, persistence and UX all depend on it.
- Cloud work can run in parallel with trading-core work **only after** Week 5
  canonical API because it must not touch the hot path.
- Any slip in Weeks 2–4 should delay Weeks 5–8, not compress safety tests.

---

## 7. Staffing assumptions

- One Rust engineer (agent-assisted) on core/ledger/risk/execution.
- One frontend/API engineer on Weeks 5–7 and 9–10.
- Part-time security reviewer for Week 7 and Week 12.
- Product/legal input in Weeks 11–12.

If only one engineer is available, the realistic outcome is M0–M3 plus part of
M2 by Week 12; cloud/billing should move beyond the window.
