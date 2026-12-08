# AEGIS Security Findings (Week 1 / M0)

- **Baseline:** committed `98ff5ef`
- **Audit date:** 2026-12-08
- **Scope:** authentication, authorization, secrets, signing, cloud boundary,
  supply chain, deployment, tenant model, live-trading gating.
- **Out of scope:** penetration testing, live provider account review, legal review.
- **Live trading was not enabled or exercised.**

Severity uses: **Critical** (direct loss of funds/keys), **High** (credential or
command compromise), **Medium** (defense-in-depth / availability), **Low**
(hygiene). Status uses: **OPEN**, **PARTIAL**, **ACCEPTED RISK**, **FIXED**.

---

## 1. Summary

| ID | Severity | Finding | Status |
|---|---|---|---|
| F-01 | **Critical** | Hosted Render config declares exchange API keys and a Solana private key | OPEN |
| F-02 | **High** | API auth is opt-in; when `API_TOKEN` is unset the command surface is unauthenticated | OPEN |
| F-03 | **High** | CORS reflects any `Origin` and sets `allow-credentials: true` on preflight | OPEN |
| F-04 | **High** | No encrypted local vault or OS keychain; signing key read from environment | OPEN |
| F-05 | **High** | No account/tenant plane, so no tenant isolation, IDOR protection or audit trail | OPEN |
| F-06 | **Medium** | Single global token bucket; one client can exhaust the budget | OPEN |
| F-07 | **Medium** | `/metrics` is public (outside `/api` auth scope) | OPEN |
| F-08 | **Medium** | CI has no secret scan, dependency audit, container scan or SBOM | OPEN |
| F-09 | **Medium** | No transaction simulation or Token-2022/mint policy before Solana signing | OPEN |
| F-10 | **Medium** | Postgres-only durability; no local encrypted journal; backups/restore unproven | OPEN |
| F-11 | **Medium** | No request IDs or enumerated error codes; limited security audit trail | OPEN |
| F-12 | **Medium** | Auto-deploy `main` to production with no staging/immutable-image gate | OPEN |
| F-13 | **Low** | Permissive body limit exists (16 KiB) but no per-user limits or abuse detection | PARTIAL |
| F-14 | **Info** | `.env` and key material are correctly git-ignored; only `.env.example` is tracked | ACCEPTED |
| F-15 | **Info** | Signing key parsing uses `Zeroizing`; no key value was found in logs | ACCEPTED (keep testing) |

**Bottom line:** the local paper product is not exposed to funds today because
live CEX is unwired and Solana live is multi-gated. However, the deployment model
violates the playbook's central security rule (cloud must never hold signing or
exchange secrets), and the public command surface is unsafe by default. These
must be fixed before any hosted beta or live path expansion.

---

## 2. Detailed findings

### F-01 — Critical — Cloud holds exchange and signing secrets

**Evidence**

`render.yaml` declares these on the hosted `aegis` web service:

```yaml
- key: AEGIS_CEX_API_KEY
  sync: false
- key: AEGIS_CEX_SECRET_KEY
  sync: false
- key: AEGIS_CEX_PASSPHRASE
  sync: false
- key: AEGIS_SOLANA_PRIVATE_KEY
  sync: false
- key: AEGIS_SOLANA_JUPITER_API_KEY
  sync: false
- key: AEGIS_SOLANA_GEYSER_TOKEN
  sync: false
```

**Why it is critical**

The Build-to-Launch playbook states: *"Cloud must never hold exchange API
secrets, seed phrases or signing keys."* The upgrade playbook states private keys
must never go to a cloud demo, telemetry, logs, API responses or crash reports.
Declaring these variables on a managed host puts signing authority and exchange
credentials in a third-party control plane and in the deployed process
environment. A Render account compromise, an over-broad collaborator, a crash
dump, or a mis-scoped support bundle could expose them.

**Impact**

- Direct loss of exchange funds if CEX keys are ever valid.
- Direct loss of Solana wallet funds if `AEGIS_SOLANA_PRIVATE_KEY` is set.
- Violates the architecture rule even if live flags remain false, because the
  secret exists in the cloud environment.

**Remediation**

1. Remove all secret-bearing keys from `render.yaml`. Keep only placeholders in
   `.env.example`; production cloud must run paper-only with no signing material.
2. Signing and exchange credentials live only on the trader's local machine in an
   encrypted vault unlocked via OS keychain (see F-04).
3. Add a CI check that fails if `render.yaml` contains `PRIVATE_KEY`,
   `SECRET_KEY`, `PASSPHRASE` or seed material.
4. If a hosted live service is ever required, use a dedicated signer service with
   hardware-backed keys and explicit human approval — not the demo container.

**Acceptance:** `render.yaml` contains no private key/secret env names; secret
scan passes; deployment doc states cloud is paper-only.

---

### F-02 — High — Authentication is opt-in and command surface is unauthenticated by default

**Evidence**

- `crates/api/src/lib.rs:41–43` — `pub token: Option<String>`.
- `crates/api/src/lib.rs:66` — `ApiState::new` sets `token: None`.
- `crates/api/src/lib.rs:153–157` — auth middleware is attached **only if**
  `state.token.is_some()`.
- `crates/core/src/config.rs:80–91` — token is loaded only from `LQ_API_TOKEN`
  or `API_TOKEN`.
- `crates/api/src/lib.rs` routes include `POST /api/v1/control/start`,
  `/stop`, `/reset`, `/kill`, and `POST /api/v1/solana/swap`.
- `crates/api/src/lib.rs:226–233` — only paths starting with `/api/` are
  protected, and `/api/v1/health` is explicitly exempt.

**Impact**

If `API_TOKEN` is missing or empty in a deployment, anyone who can reach the
service can start/stop/reset the engine, trip or release the kill switch, read
state, and (in a live-gated build) submit Solana swap commands. This is a
fail-open design on the most sensitive surface.

**Remediation**

1. Change the default to fail closed when the API is bound to a non-loopback
   address: require a token or refuse to start (with an explicit
   `LQ_ALLOW_UNAUTHENTICATED_DEV=true` escape hatch for localhost).
2. Require auth on `/metrics` and any future paper order endpoints.
3. Scope control tokens separately from read tokens (operator vs viewer).
4. Add tests: unauthenticated start/kill/swap ⇒ 401; authenticated ⇒ allowed.

**Acceptance:** a non-loopback bind without a token fails startup; auth tests
cover every command route.

---

### F-03 — High — Permissive CORS with credentials

**Evidence**

`crates/api/src/lib.rs:281–308`:

```rust
let origin = request.headers().get(ORIGIN).cloned();
...
headers.insert("access-control-allow-origin",
    HeaderValue::from_str(origin.to_str().unwrap_or("*")) ...);
...
if method == Method::OPTIONS {
    headers.insert("access-control-allow-credentials",
        HeaderValue::from_static("true"));
}
```

The code reflects **any** supplied `Origin` and advertises credentials on
preflight. The comment says this is intentional for a local/paper tool, but the
same router is deployed to Render.

**Impact**

A malicious site can issue credentialed cross-origin requests to a deployment
where the browser holds a token (e.g., token stored in the dashboard). Combined
with F-02, cross-site command requests become easier.

**Remediation**

1. Use an explicit allowlist from configuration
   (`LQ_CORS_ALLOWED_ORIGINS`), defaulting to the dashboard origin only.
2. Do not reflect `Origin`; return `*` only for truly public read-only endpoints.
3. Only set `allow-credentials` when the origin is allowlisted.
4. Add tests for allowed and rejected origins.

**Acceptance:** non-allowlisted origin receives no ACAO header; preflight is
rejected.

---

### F-04 — High — No local vault or OS keychain; key from environment

**Evidence**

- `crates/solana/execution/src/live.rs:177–179`:
  `SolanaLiveExecutor::from_env()` reads `AEGIS_SOLANA_PRIVATE_KEY` via
  `required_env`.
- `live.rs:711–750` `decode_key` accepts hex/base58 seed or 64-byte keypair and
  builds a `SigningKey` in process memory.
- No `keyring`, `argon2`, `aes-gcm` or vault module anywhere (dependency scan).
- `crates/solana/execution/src/live.rs` uses `Zeroizing` for the raw string,
  which is good hygiene but not a vault.

**Impact**

- Keys live in environment variables and process memory for the whole process
  lifetime, not a short unlock window.
- No tamper detection, no password-derived encryption, no keychain integration.
- A crash dump, `/proc` access, or platform env inspection can expose the key.
- No separation between read-only market mode and signing-enabled mode beyond
  flags.

**Remediation**

Implement the playbook's M2 vault work:

1. Encrypted vault file under `~/.aegis/` with a versioned header.
2. Argon2id key derivation with a unique random salt.
3. AES-256-GCM with a fresh nonce per encryption; authenticate metadata.
4. OS keychain for unlock material; secure manual unlock fallback.
5. `Signer` trait so execution receives a capability, never raw bytes.
6. Keep decrypted material only for the shortest practical window.
7. Add wrong-password, tamper, truncated-ciphertext, nonce-uniqueness and
   secret-redaction tests.

**Acceptance:** no `*_PRIVATE_KEY` env dependency in the default path; vault
tests pass; independent review completed before live expansion.

---

### F-05 — High — No account/tenant plane or authorization model

**Evidence**

- No `app_users`, `devices`, `subscriptions`, `entitlements`, `audit_events`,
  `tenant` or RLS code exists (repository-wide search).
- Postgres schema in `crates/persistence/src/postgres.rs` contains only trading
  tables: `market_data`, `executions`, `order_events`,
  `solana_daily_risk_budget`, `solana_execution_attempts`.
- The API has a single optional bearer token, not users or roles.

**Impact**

- No way to isolate one trader's data from another in any future cloud service.
- No IDOR/authorization tests can exist yet.
- No audit trail for who changed a subscription, entitlement or device.
- Blocks M4/M5 safely; building billing without this would create a
  cross-tenant vulnerability.

**Remediation**

1. Build the cloud account plane (M4) before billing: identity, users, devices,
   tenant-scoped rows, authorization checks.
2. Add RLS where practical plus application-level checks.
3. Add audit events and IDOR tests.
4. Never store exchange secrets, seeds or signing keys in cloud tables.

**Acceptance:** cross-tenant access tests fail closed; audit events recorded;
schema reviewed.

---

### F-06 — Medium — Global rate limit is shared and coarse

**Evidence**

`crates/api/src/lib.rs:147–151`:

```rust
.layer(axum::middleware::from_fn_with_state(
    RateLimiter::new(1000.0, 300.0),
    rate_limit,
))
```

The limiter is a single process-wide bucket (`tokens: f64`). There is no
per-IP, per-user or per-route limit, and no login abuse detection.

**Impact**

One client can exhaust the global budget and deny service to others; a shared
bucket also hides which caller is abusive.

**Remediation**

- Per-IP/per-token buckets with bounded cardinality (e.g., governor/tower).
- Stricter limits on command routes than read routes.
- Redis-backed limits only when multiple instances exist.
- Structured 429 responses with retry hints.

**Acceptance:** abuse test shows one caller cannot exhaust another's budget.

---

### F-07 — Medium — `/metrics` is public

**Evidence**

`crates/api/src/lib.rs:126` adds `.route("/metrics", get(metrics))`; the auth
middleware only protects paths starting with `/api/` (`:226–233`).

**Impact**

Operational data (request counts, latencies, reject reasons, uptime) is exposed
to anyone who can reach the service. This is lower risk than command access but
aids reconnaissance.

**Remediation**

- Bind metrics to a private interface/port by default (already possible with
  `LQ_DISABLE_METRICS_PORT`), or require auth/network policy for `/metrics`.
- Never include secrets, tokens or raw order payloads in metrics labels.

**Acceptance:** `/metrics` requires auth or is not publicly routable.

---

### F-08 — Medium — Supply-chain and secret scanning absent from CI

**Evidence**

`.github/workflows/ci-cd.yml` runs checkout, Rust toolchain, fmt, clippy, tests,
web typecheck/build, Docker build/smoke and Render deploy. There is no:

- secret scan (gitleaks/trufflehog),
- dependency audit (`cargo audit`, `cargo deny`, `npm audit`),
- container image scan (Trivy/Grype),
- SBOM generation,
- signed artifact/checksum step.

**Impact**

A leaked credential or vulnerable dependency can reach production without a
gate. Release artifacts cannot be verified.

**Remediation**

Add CI jobs for secret scanning, `cargo audit`/`cargo deny`, `npm audit`,
container scan, and SBOM (CycloneDX). Fail the pipeline on high/critical
findings. Publish artifacts with SHA-256 manifests.

**Acceptance:** CI fails on an injected test secret and on a known-vulnerable
dependency.

---

### F-09 — Medium — No transaction simulation or token-risk policy before Solana signing

**Evidence**

- No `simulateTransaction` / `simulate_transaction` call in
  `crates/solana/execution`.
- No `token2022`, `freeze_authority`, `transfer_hook`, `permanent_delegate`,
  `transfer_fee` or `mint_authority` handling.
- `crates/solana/execution/src/live.rs` builds/sends Jupiter swaps with
  slippage/priority-fee settings, but no preflight simulation gate.

**Impact**

A live Solana swap can fail or behave unexpectedly (frozen mint, transfer hook,
unexpected fee) after signing. The playbook requires simulation and Token-2022
policy checks before signing.

**Remediation**

1. Simulate every transaction and fail closed on simulation error.
2. Enforce min-out, max price impact, compute budget and priority-fee caps.
3. Implement mint policy: owner/program, decimals, freeze authority, transfer
   hooks, permanent delegate, default account state, transfer fees.
4. Reject quotes older than the configured slot/staleness bound.
5. Add known-vector and deny-policy tests.

**Acceptance:** simulation failure blocks signing; token-policy tests pass.

---

### F-10 — Medium — Durability is Postgres-only and recovery is unproven

**Evidence**

- `crates/persistence` has only `postgres` module.
- No SQLite dependency or local account journal.
- `render.yaml` declares managed Postgres, but no backup/restore drill exists.
- WAL exists (`lq-sequencer`) but is separate from the account ledger (which
  does not exist yet).

**Impact**

Local-first traders cannot persist without a database service; a cloud outage
or lost database can lose account history. The playbook requires a local
SQLite/WAL journal and tested recovery.

**Remediation**

- Add local SQLite journal + encrypted snapshots for the trading plane.
- Keep cloud Postgres for SaaS metadata only.
- Define RPO/RTO and run a restore drill.
- Add crash-injection tests around snapshot/restart.

**Acceptance:** clean local install persists and recovers without cloud; restore
drill recorded.

---

### F-11 — Medium — Limited request tracing and audit trail

**Evidence**

- No request-ID middleware in `crates/api`.
- Errors are ad-hoc JSON `{ "error": "..." }`, not enumerated codes.
- No `audit_events` table or append-only security log.

**Impact**

Incident response cannot correlate a request across logs; support cannot prove
who changed what.

**Remediation**

- Add request IDs (propagate to logs and responses).
- Enumerate error codes.
- Add append-only audit events for auth, control, entitlement and billing
  actions.
- Scrub secrets from structured logs.

**Acceptance:** every command response carries a request ID; audit table populated.

---

### F-12 — Medium — Auto-deploy to production without staging or immutable promotion

**Evidence**

`render.yaml`: `autoDeploy: true`; `.github/workflows/ci-cd.yml` deploys on every
push to `main` (and manual dispatch) to the `production` environment. No staging
environment, no image digest promotion, no rollback job.

**Impact**

A bad merge reaches production automatically. Rollback depends on the platform,
not a tested procedure.

**Remediation**

- Add staging; promote the same immutable image digest to production.
- Require manual approval for production.
- Add rollback and database forward-fix procedures; exercise them.

**Acceptance:** staging → approval → production promotion demonstrated; rollback drill.

---

### F-13 — Low — Body limit present, per-user abuse controls absent

**Evidence**

`RequestBodyLimitLayer::new(16 * 1024)` is applied (`lib.rs:145`). No per-user
limits, login abuse detection, or timeouts beyond defaults.

**Impact**

Basic memory protection exists; targeted abuse is still possible.

**Remediation:** per-route limits, timeouts, abuse detection. **Acceptance:**
abuse tests pass.

---

## 3. Positive security properties observed

- **Live trading is off by default.** `Mode::default() = Paper`; live CEX startup
  bails (`engine.rs:158–161`); Solana live requires multiple explicit opt-ins.
- **Bearer token comparison is constant-time** (`token_matches`, `subtle`).
- **Body size limit** is applied before buffering.
- **Secrets are git-ignored.** `.env`, `*.pem`, `*.key`, `*.secret`, `*.token`
  are ignored; only `.env.example` is tracked.
- **Signing key material is wrapped in `Zeroizing`** in the Solana live path.
- **Kill switch and reject reason codes** exist and are exposed to operators.
- **Solana live requires Postgres + unresolved-attempt reconciliation** before
  startup.
- **Docker runtime is non-root** (UID 65532) with a minimal Debian image.

---

## 4. Threat model (lightweight)

| Asset | Threat | Current control | Gap |
|---|---|---|---|
| Exchange API keys | Cloud compromise, log leak | none in code; env-based | declared in Render (F-01) |
| Solana private key | Env inspection, crash dump | `Zeroizing`, opt-in flags | no vault (F-04) |
| Control plane | Unauthorized start/kill/swap | optional token | fail-open default (F-02) |
| Browser session | CSRF/cross-origin command | none | permissive CORS (F-03) |
| User data (future) | Cross-tenant read | none | no tenant model (F-05) |
| Billing entitlements | Forged webhook/redirect | none | not built (M5) |
| Supply chain | Malicious dependency/image | fmt/clippy/tests only | no scans (F-08) |
| Trading availability | Request flood | global bucket | shared budget (F-06) |

---

## 5. Remediation order

1. **Immediately (Week 1 close):** remove secret-bearing env vars from
   `render.yaml`; document cloud as paper-only (F-01).
2. **Week 2–3:** fail-closed auth on non-loopback bind; CORS allowlist; protect
   metrics (F-02, F-03, F-07).
3. **Week 4–6:** local vault + signer boundary; remove env-key default (F-04).
4. **Week 7–8:** transaction simulation + Token-2022 policy (F-09).
5. **Week 9–10:** account plane with tenant isolation before billing (F-05).
6. **Week 11:** CI scans, SBOM, staging promotion, restore drill (F-08, F-10, F-12).
7. **Ongoing:** request IDs, audit events, abuse controls (F-06, F-11, F-13).

---

## 6. Release-blocking security gates

No public/hosted release until:

- [ ] `render.yaml` contains no exchange/signing secrets.
- [ ] Non-loopback API refuses to start without auth.
- [ ] CORS is an explicit allowlist.
- [ ] `/metrics` is protected or private.
- [ ] Secret scan + dependency audit + container scan pass in CI.
- [ ] Vault/signing review complete before any live expansion.
- [ ] Tenant isolation tests pass before billing goes live.
- [ ] Restore drill completed.
