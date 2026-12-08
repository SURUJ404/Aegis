# AEGIS Technical Decisions and Automation Policy

- **As of:** 2026-12-08 (Week 1 / M0)
- **Status key:** **ACCEPTED** (adopt now) · **PROPOSED** (needs owner sign-off) ·
  **DEFERRED** (post-Week 12).

These decisions are derived from the two playbooks and the actual code at
`98ff5ef`. They are constraints for Weeks 2–12, not claims that the work is done.

---

## A. Architecture and correctness decisions

### TD-001 — Audit against committed HEAD; isolate dirty work

**Status:** ACCEPTED

The working tree does not compile and contains an f64 ledger experiment. All
future work starts from `98ff5ef` on a clean branch. The dirty work is preserved
(stash/branch) for reference, not committed as-is.

**Consequences:** no implementation may use the dirty tree as a baseline; B-01
must be resolved first.

---

### TD-002 — Authoritative money stays `rust_decimal::Decimal`

**Status:** ACCEPTED

The repo already uses `Decimal` for `Money`, `Price`, `Qty` and `Amount`
(`crates/types/src/money.rs`), and integer ticks/lots in the book
(`crates/orderbook/src/book.rs`). Keep this. Do **not** introduce f64 or a new
parallel integer-money type unless a measured hot-path need appears.

**Consequence:** any ledger/account arithmetic uses checked `Decimal` operations.
Configuration values currently expressed as f64 basis points must be converted
once at the boundary and treated as decimal thereafter. A review rule forbids f64
fields in account/ledger/order types.

---

### TD-003 — Reservations are keyed by order ID and serialized by one owner

**Status:** ACCEPTED

A single aggregate `reserved_cash` is insufficient. Track:

```text
Reservation { order_id, asset, original, remaining, status: Active|Released|Consumed }
```

Mutations go through the existing state owner. Reserve/release/consume are
idempotent by order ID.

**Consequences:** cancel/fill races are serialized; duplicate release is
harmless; partial fills consume and release excess exactly once.

---

### TD-004 — Risk is a capability boundary, not a helper

**Status:** ACCEPTED

Only the risk gate may construct `ApprovedOrder`. Execution venues accept an
approved capability, not a raw `Order`/intent. A single dispatch chokepoint calls
freshness, worst-case cost, balance/reserve, exposure and kill-switch checks in a
fixed order.

**Consequences:** new API/TUI/strategy paths cannot bypass validation. Tests must
prove a raw order cannot reach a venue.

**Implemented (Week 3):** `crates/risk/src/approval.rs` mints `ApprovedOrder`
only inside `lq-risk`; `ExecutionVenue::place_order` takes `&ApprovedOrder`.
Trading-engine and backtest dispatch migrated; stale/crossed gate runs first.

---

### TD-005 — The API is a read/control projection; the engine owns state

**Status:** ACCEPTED

The API may read `EngineState` and publish control events. It must not maintain a
shadow `PaperAccount`. Account truth lives in the ledger owned by the engine.

**Consequences:** cash/reserved/available/equity are added to canonical engine
state, not computed in the frontend or API.

---

### TD-006 — Timeout after submit becomes `Unknown`, never `Failed`

**Status:** ACCEPTED

Add `RiskApproved`, `Failed` and `Unknown` to `OrderStatus`. A post-submit
timeout is `Unknown` (the venue may have accepted it). Reconcile by
`client_order_id` before retrying; never blind-resubmit.

**Consequences:** lifecycle and persistence must store enough identity to
reconcile. Reconciliation is a startup and periodic activity.

**Implemented (Week 3):** `OrderStatus::{RiskApproved,Unknown,Failed}`,
`OrderStateMachine::mark_unknown/reconcile`, and trading-engine timeout handling
that marks `Unknown` and logs `client_order_id`. Durable reconciliation is later.

---

### TD-007 — Local SQLite journal; cloud Postgres for SaaS metadata only

**Status:** ACCEPTED

Trading-plane durability is local (SQLite + WAL/snapshots). Managed Postgres is
for users, devices, subscriptions, entitlements, webhook inbox, audit and sync
metadata. Cloud is never the authoritative trading ledger and never in the
synchronous order path.

**Consequences:** local trading must work with cloud offline. Cloud outage cannot
block cancel/kill/flatten or local records.

---

### TD-008 — Signing keys live only in a local vault

**Status:** ACCEPTED

Implement an encrypted vault (Argon2id + AES-256-GCM, versioned format) with OS
keychain unlock where available. Execution receives a `Signer` capability, never
raw seed bytes. Live mode requires explicit confirmation.

**Consequences:** `AEGIS_SOLANA_PRIVATE_KEY` is removed as the default production
path; cloud deployments carry no signing material.

---

### TD-009 — Hosted cloud is paper-only and secret-free

**Status:** ACCEPTED

The Render demo must not receive exchange API keys, Solana private keys, seed
phrases or signing material. Enforce paper mode at deploy configuration and
reject live adapter initialization in the demo environment.

**Consequences:** remove secret env declarations from `render.yaml` now. Any live
capability is local-only and separately approved.

---

### TD-010 — Billing is provider-neutral; Razorpay first

**Status:** PROPOSED (depends on launch geography)

Define `BillingProvider` and start with Razorpay test mode for an India-first
launch, with a mock provider for CI. Never store card data. Verify raw-body
webhooks, persist unique provider event IDs, process idempotently.

**Consequences:** no entitlement from browser redirects; entitlements are
server-derived. Stripe is a later adapter if merchant eligibility is confirmed.

---

### TD-011 — Tenant-scoped cloud schema with application authZ (+ RLS where practical)

**Status:** ACCEPTED

Every user-owned row carries `user_id`/tenant scope. Add indexes and
authorization tests (IDOR/cross-tenant). Use RLS where practical in addition to
application checks.

**Consequences:** account plane (M4) precedes billing (M5).

---

### TD-012 — Staging + immutable image promotion

**Status:** PROPOSED

Build once, verify in staging, promote the same image digest to production with
manual approval. No auto-deploy of `main` directly to production.

**Consequences:** adds a staging environment and digest-based deploy; slows
delivery slightly but enables rollback.

---

### TD-013 — Advanced algorithms are post-Week-12

**Status:** PROPOSED

TWAP, Iceberg, Chase-Limit and delta hedge are deferred. The 12-week window is
reserved for ledger, risk, lifecycle, persistence, vault, UX, account plane,
billing and ops.

**Consequences:** these features cannot be promised to beta users as included in
the initial launch.

---

### TD-014 — Secrets come from a vault/secret manager, never committed config

**Status:** ACCEPTED

`.env` and key files stay git-ignored (already true). Production secrets come
from a platform secret manager for cloud metadata only; trading/signing secrets
come from the local vault. CI must scan for secrets.

**Consequences:** `.env.example` contains placeholders only; a CI secret-scan job
is mandatory.

---

### TD-015 — Versioned event envelope and schema

**Status:** PROPOSED

Adopt a single envelope with `event_id`, `stream_id`, `sequence`,
`occurred_at_ns`, `schema_version`, `source`, `payload` across WAL and
persistence. Deduplicate by `event_id`, reject gaps/corruption explicitly.

**Consequences:** migration/versioning work in Week 6; replay hash includes schema
version.

---

## B. Automation vs approval policy

This is the operating contract for the coding agent and the human owner.

### B.1 Agent may do autonomously (with tests and evidence)

| Action | Conditions |
|---|---|
| Read/inspect any non-secret file | Always; never print secret values |
| Write audit/roadmap/docs | Always |
| Run fmt, clippy, tests, builds, benchmarks | Always; report failures honestly |
| Create branches/worktrees | Except force-removal of user work |
| Implement scoped changes in paper/local/non-live crates | Must include tests; must not change live semantics |
| Add/repair tests, CI checks, lint rules | Must keep pipeline green |
| Add dev-only migrations / local SQLite schema | Must be reversible and documented |
| Refactor within one workstream | No broad rewrite; preserve public APIs where practical |
| Commit verified changes to a feature branch | Only after fmt/clippy/tests pass; never commit secrets |
| Update docs/config examples to match behavior | Must not claim unverified features |

### B.2 Agent must request human approval before

| Action | Why |
|---|---|
| Changing any live adapter, live gating flag or signing path | Funds/security risk |
| Enabling live trading, mainnet swaps or real exchange orders | Explicitly forbidden by plan |
| Changing `render.yaml` in a way that adds secrets or enables live | Cloud boundary |
| Production deploy / promote to production | Irreversible user impact |
| Destructive DB migration or data deletion | Data loss |
| Spending money / creating paid provider accounts | Commercial commitment |
| Changing pricing, plans, entitlements policy | Business/legal |
| External legal/privacy/refund text | Legal review |
| Force-push, delete branches, remove worktrees with uncommitted work | User work loss |
| Adding a new external dependency with security impact | Supply chain |
| Weakening/removing a test or safety check | Safety regression |

### B.3 Never automate

| Action | Reason |
|---|---|
| Enable live trading as a side effect | Non-negotiable rule |
| Log/print secrets, keys, seed phrases, auth headers | Security |
| Grant paid entitlement from a client redirect | Billing integrity |
| Bypass or stub the risk gate in production code | Safety |
| Commit `.env`, keys, vault files or real credentials | Security |
| Claim a milestone complete without test/runtime evidence | Integrity |
| Hide failing tests/compiler errors | Integrity |

### B.4 Human-only decisions (not delegable)

- Launch geography and legal eligibility.
- Final plan names/prices/trial/refund policy.
- Identity provider and data residency.
- Which venues are supported for live trading.
- Whether settings sync is opt-in and what data is synced.
- Revenue model (software subscription vs referral/platform fees).
- Approval to enable any live execution.

---

## C. Open decisions required

| ID | Decision | Needed by | Default if undecided |
|---|---|---|---|
| OD-01 | Launch geography (India-only / global / staged) | Week 9 | India-first, Razorpay sandbox only |
| OD-02 | Identity provider | Week 9 | Mature OIDC provider, region TBD |
| OD-03 | Plan names/prices/trial/grace/refund | Week 10 | Test pricing only; no public charge |
| OD-04 | Supported live venues | Post-Week 12 | None; paper-only |
| OD-05 | Settings sync scope (never keys) | Week 9 | No sync |
| OD-06 | Hosting region / data residency | Week 9 | Singapore (current Render region) |
| OD-07 | Revenue model | Week 10 | Software subscription only |
| OD-08 | Whether to keep or discard dirty working-tree work | **Week 1 close** | Preserve on branch; rebuild cleanly |

---

## D. Decision log format (use for future ADRs)

```markdown
### TD-XXX — Title
**Status:** PROPOSED | ACCEPTED | SUPERSEDED
**Context:** why a decision is needed
**Decision:** what we will do
**Consequences:** trade-offs, migrations, tests
**Evidence:** links/commands
**Supersedes:** TD-YYY (if any)
```
