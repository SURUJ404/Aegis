# AEGIS Release Checklist

- **As of:** 2026-12-08 (Week 1 / M0)
- **Baseline:** `98ff5ef`
- **Use:** check only with evidence. A checked box without a command/artifact is
  invalid.
- **Live trading:** never enabled by this checklist; a separate, explicit human
  approval and independent review are required.

---

## 1. Current status snapshot

| Gate | Status | Evidence |
|---|---|---|
| Baseline fmt | ✅ PASS | `baseline_check.log` |
| Baseline clippy (`-D warnings`) | ✅ PASS | `baseline_clippy_head.log` |
| Baseline tests | ✅ PASS — 399/0/1, 77 binaries | `baseline_test_head.log` |
| Baseline web build | ✅ PASS | `baseline_web_head.log` |
| Week 2 ledger tests | ✅ PASS — 414/0/1 workspace | `week2_test.log` |
| `main` working tree | ✅ CLEAN / GREEN | `cargo check`, clippy, tests, web |
| WIP branch `wip/paper-ledger-attempt-20261208` | ❌ BROKEN — do not merge | `baseline_worktree_check.log` |
| Week 1 audit docs | ✅ COMPLETE | `docs/audit/*` |
| Week 1 roadmap docs | ✅ COMPLETE | `docs/roadmap/*` |
| Week 2 ledger | ✅ COMPLETE | `crates/core/src/state.rs` |
| Live trading | ⛔ DISABLED | design + flags |

**Verdict:** Week 1 audit deliverable is complete. **No release is approved.**

---

## 2. Every merge / weekly gate

Run from a clean branch; paste results into the weekly progress entry.

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy --workspace --all-targets -- -D warnings`
- [ ] `cargo test --workspace --locked` (record passed/failed/ignored + binaries)
- [ ] `cargo test -p lq-orderbook --test zero_alloc_invariant --release` (if touched)
- [ ] `cd web && npm ci && npx tsc --noEmit && npm run build`
- [ ] No new `f64` in account/ledger/order types
- [ ] No secret/key/seed in diff (`git diff` review + secret scan)
- [ ] No new TODO that hides a failing test
- [ ] Live path unchanged, or changed only with explicit approval (not allowed in
  this plan)
- [ ] Diff scoped to one workstream; no unrelated formatting churn
- [ ] Docs/config examples match actual behavior
- [ ] Tests added for happy path, boundary, error and race/recovery where relevant

**Current:** working tree fails the first two gates. Baseline passes.

---

## 3. Milestone gates

### M0 — Audit

- [x] Both playbooks read and mapped
- [x] Baseline commands recorded
- [x] Working-tree failures recorded, not hidden
- [x] Requirement status matrix complete
- [x] Security findings + priorities
- [x] 12-week schedule + top five blockers
- [ ] Human approves audit and B-01 disposition ← **outstanding**

### M1 — Trading core

- [x] Ledger with `Decimal`, reservations by order ID
- [x] Invariant tests: exact balance, over-reservation, duplicate release,
  partial fill, cancel/fill race, overflow/negative
- [x] `ApprovedOrder` capability; no venue call without it
- [x] Stale/crossed market rejected before dispatch
- [x] `RiskApproved`/`Failed`/`Unknown` states + timeout reconciliation
- [x] Idempotency-key primitive (API route wiring in W5)
- [ ] L2 sweep test matrix green
- [ ] Paper partial fills + reservation consumption
- [ ] Full CI green

### M2 — Local reliability and signing

- [ ] SQLite local journal + migrations
- [ ] Snapshot after committed sequence, checksum + schema version
- [ ] Crash-injection tests (append, fsync, snapshot, restart)
- [ ] 15-minute replay hash equality
- [ ] Startup open-order/position reconciliation
- [ ] Vault: Argon2id + AES-256-GCM, unique nonce, authenticated metadata
- [ ] Wrong-password/tamper/truncation/nonce/redaction tests
- [ ] `Signer` capability; no raw seed to adapters
- [ ] Secret redaction verified in logs/telemetry/API

### M3 — Trader UX

- [ ] Canonical API state exposes mode/cash/reserved/available/equity/P&L/health
- [ ] Paper order + cancel endpoints with auth, limits, idempotency
- [ ] Web ticket end-to-end; no shadow account
- [ ] Order preview: notional/fee/slippage/risk rejection
- [ ] Persistent PAPER/LIVE label; stale warning; feed age/sequence
- [ ] Execution scorecard: slippage bps, latency, fee, fill ratio, reject reason
- [ ] Kill workflow: stop / cancel-all / flatten-all distinct + confirmed
- [ ] TUI cash/reserved/stale parity

### M4 — Cloud account plane

- [ ] Users, devices, plans, subscriptions, entitlements, webhook inbox, audit
- [ ] Tenant-scoped queries + authZ/IDOR tests
- [ ] RLS where practical
- [ ] Server-derived entitlements + expiry
- [ ] Cloud outage does not block local cancel/kill or records
- [ ] No exchange/signing secrets in cloud tables or env

### M5 — Subscriptions / billing

- [ ] `BillingProvider` trait + mock provider
- [ ] Razorpay test-mode checkout (server-allowlisted plan)
- [ ] Raw-body webhook signature verification
- [ ] Durable inbox with unique `(provider,event_id)`
- [ ] Idempotent worker; duplicate/out-of-order/replay tests
- [ ] Renewal/cancel/refund/chargeback transitions
- [ ] No entitlement from browser redirect; client never sets price

### M6 — Production ops

- [ ] Staging environment; same immutable digest promoted
- [ ] Manual production approval
- [ ] Secret scan, `cargo audit`/`cargo deny`, `npm audit`, container scan
- [ ] SBOM + SHA-256 checksums + signed manifest
- [ ] Managed Postgres backups/PITR; restore drill recorded (RPO/RTO)
- [ ] OTel/Sentry + request IDs + secret scrubbing
- [ ] Readiness probe (DB/migrations) distinct from liveness
- [ ] Rollback + forward-fix procedure tested
- [ ] Cost limits/alerts configured

### M7 — Closed beta

- [ ] 10–25 paper-first traders
- [ ] Support rota + incident runbook
- [ ] No unresolved critical/high defects
- [ ] Cohort completes test plan (reconnect, crash recovery, onboarding)
- [ ] Feedback and defect list triaged

### M8 — Launch candidate

- [ ] Beta exit criteria met
- [ ] Per-target builds + clean install/upgrade test
- [ ] Checksums/SBOM/signatures published
- [ ] Legal/privacy/refund/jurisdiction package reviewed
- [ ] Pricing/plan docs match server entitlements
- [ ] Status page + changelog + support contacts
- [ ] Launch rollback plan approved

### M9 — Public launch (post-Week 12)

- [ ] SLOs measured, not claimed
- [ ] 99% valid webhooks processed within 2 minutes (measured)
- [ ] Gradual rollout + 30-day hardening
- [ ] Weekly review: activation, conversion, churn, refunds, crashes, margin
- [ ] Incident response exercised

---

## 4. Security release gates

- [ ] `render.yaml` contains no exchange/signing secrets
- [ ] Non-loopback API refuses to start without auth
- [ ] CORS is an explicit allowlist
- [ ] `/metrics` protected or private
- [ ] Secret scan clean
- [ ] Dependency audit has no unmitigated high/critical
- [ ] Container scan clean
- [ ] Vault/signing review complete before any live expansion
- [ ] Tenant isolation tests pass before billing
- [ ] No secret in logs/telemetry/API/frontend bundle
- [ ] Restore drill completed

---

## 5. Artifact checklist (release)

- [ ] Version + commit SHA recorded
- [ ] Target triple(s) built explicitly
- [ ] SHA-256 checksums generated
- [ ] Release manifest (version, commit, target, build date)
- [ ] SBOM (CycloneDX) attached
- [ ] Dependency audit output attached
- [ ] Signed artifacts where feasible
- [ ] Clean-install test on each supported OS
- [ ] Upgrade/rollback instructions
- [ ] Docker image digest recorded and promoted
- [ ] Database migration compatibility (expand/contract)

---

## 6. Live-trading gate (separate; NOT part of this plan)

Live trading must remain disabled unless **all** of the following are true and
independently reviewed:

- [ ] Core ledger/risk/lifecycle gates are complete and audited
- [ ] Vault + signer boundary independently reviewed
- [ ] Transaction simulation + token policy complete (Solana)
- [ ] Reconciliation and kill/flatten drills passed
- [ ] Venue certification and rate-limit testing complete
- [ ] Legal/regulatory review complete for the target jurisdiction
- [ ] Explicit written human approval
- [ ] Small-capital canary with monitoring and rollback
- [ ] No unresolved critical/high security findings

**Current:** not satisfied. Live CEX is unwired; Solana live is not
mainnet-verified. Do not enable.

---

## 7. Sign-off

| Role | Name | Date | Decision |
|---|---|---|---|
| Engineering | | | |
| Security reviewer | | | |
| Product | | | |
| Legal/compliance | | | |

A release is approved only when every applicable box is checked with evidence and
all four signatures are present.
