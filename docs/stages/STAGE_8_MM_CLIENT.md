# Stage 8 Design Note: External Market-Making Client

**Status:** implemented and validated in-process + over real HTTP (paper-only)

**Scope:** new `lq-mm-client` crate and `mm-client` binary. The strategy now
talks *signed commands* to the authenticated Gateway instead of being embedded
in the money path. No venue adapter, no live switch, no production credentials.

## What changed

Before Stage 8 the market maker ran inside the engine/backtest loop and handed
orders directly to the paper venue. Stage 8 introduces an external client:

```
MarketState (paper feed) ──► QuotePlanner ──► PlaceOrderCmd
                                 │                 │
                                 │        ClientSigner (Ed25519, nonce)
                                 │                 │
                                 └────────► GatewayClient
                                                   │  POST /v1/orders
                                                   ▼
                                          lq-gateway edge checks
                                                   │
                                          Sequencer<PerpsState>
                                                   │  WAL + deterministic apply
                                                   ▼
                                          committed sequence / state hash
```

The client uses the **same** `MarketMakingStrategy` as the in-process demo and
the backtest, but it holds no `PerpsState` and cannot mutate the money state
machine directly. The only write path is the Gateway ingress, which authenticates
each envelope and forces `owner = authenticated client_id`.

Modules:

| Module | Responsibility |
|---|---|
| `signer` | Ed25519 key loading, strictly increasing nonce, canonical envelope signing via `lq-gateway` |
| `planner` | deterministic `MarketState` → quote legs → `PlaceOrderCmd`; deterministic order ids from a session seed |
| `client` | HTTP submission, stale/duplicate/rate/transport classification, bounded retry/backoff |
| `runner` | quote lifecycle: cancel previous legs, place replacements, track live orders |
| `clock` | `SystemClock` for paper runs, `FixedClock` for tests |

The `mm-client` binary reads `MarketState[]` JSON (or a built-in demo), prints
its public key for operator registration, and submits the planned quotes. It is
paper-only by construction.

## Gateway interaction and failure handling

| Gateway outcome | HTTP | Client mapping | Behaviour |
|---|---|---|---|
| accepted | `200 {accepted:true}` | `Accepted {global_seq}` | command committed with its sequence |
| nonce replay | `409` | `Duplicate` | treated as idempotent; the same order is **never** replayed |
| stale/future timestamp | `400 timestamp_stale` / `timestamp_in_future` | `Stale` (low level) | high-level call re-signs with a fresh clock/nonce and retries |
| rate limit | `429` | retried | bounded backoff, new nonce per attempt |
| schema/auth reject | `400/401/403` | `Rejected {code}` | no retry; surfaced to the strategy |
| transport / 5xx | — | retried | bounded backoff; after exhaustion the outcome is explicitly **unknown** |

`GatewayClient::submit_envelope` sends one already-signed envelope with no
retries (used to demonstrate duplicate/stale classification).
`submit_command` is the normal path and owns the retry policy. Every attempt
uses a new nonce; a duplicate response is never converted into a second order.

Rate limiting and nonce state live at the Gateway edge, so two client processes
sharing one `client_id` would race the nonce sequence. A deployment should give
each process a distinct registered identity.

## Deterministic order ids

`QuotePlanner` assigns order ids from `(session_seed, monotonic counter)` using
`Uuid::from_u128`, not `Uuid::new_v4()`. The same seed and the same strategy
calls therefore produce identical order ids, prices, quantities and client
order ids across runs. This is what makes replay/parity testable. The seed is
session-scoped; a restart with the same seed intentionally reproduces the same
ids for the same decision sequence (paper replay), while production would use a
fresh persisted seed/nonce source.

The strategy still uses `f64` for analytics (spread bps, imbalance, volatility).
Those fields never become money: signed prices/quantities are `Decimal`.

## Backtest parity

`BacktestRunner::enable_observation(true)` records, for every strategy call, the
exact `MarketState`, inventory, position, flags and `StrategyDecision`.
`tests/backtest_parity.rs` then:

1. runs a 400-event synthetic backtest;
2. replays every recorded observation through a fresh `QuotePlanner`;
3. requires identical decision kind, quote legs, reason and timestamp;
4. runs a second planner with the same seed and requires byte-identical order
   views (id, side, price, qty, client order id).

This proves the external client's decision/order generation is the same as the
in-process backtest for the same inputs. It is a **decision-level** parity
claim, not a claim that the Gateway/sequencer reproduces the backtest's fill
accounting. Fills are exercised separately in the paper E2E test.

## Paper E2E tests (executed)

`cargo test -p lq-mm-client --test paper_e2e -- --test-threads=1` — **7/7 pass**.
Each test starts a real Axum Gateway on loopback with a funded paper subaccount:

| Test | Proves |
|---|---|
| `signed_quotes_are_committed_and_fill_in_paper_state` | two signed quote legs are admitted and sequenced; a crossing order fills a maker and updates both subaccounts |
| `duplicate_nonce_is_idempotent_and_never_applied_twice` | replayed envelope returns `409`, adds no sequence and no order |
| `stale_timestamp_is_rejected_then_resigned_and_accepted` | stale envelope is classified; high-level client re-signs with a fresh timestamp and succeeds |
| `invalid_schema_is_rejected_without_retry` | zero quantity is rejected at the edge with no WAL write |
| `rate_limit_is_retried_with_backoff` | `429` is retried and succeeds after the window |
| `reconnect_retries_until_gateway_returns` | transport failure while down is `Retryable`; the same endpoint is retried and accepts after restart |
| `quote_refresh_cancels_previous_orders` | refresh cancels old legs before placing replacements, leaving exactly two live orders |

`cargo test -p lq-mm-client --test backtest_parity` — **1/1 pass**.

## Running the paper demo

1. Start the paper Gateway (Stage 5 binary) and register the client:
   ```sh
   curl -XPOST localhost:8080/control/clients \
     -H 'authorization: Bearer <operator-token>' \
     -H 'content-type: application/json' \
     -d '{"client_id":"mm-1","public_key_hex":"<printed at startup>"}'
   ```
2. Fund the subaccount through the sequencer/operator path (the client cannot
   deposit).
3. Run:
   ```sh
   AEGIS_MM_GATEWAY_URL=http://127.0.0.1:8080 \
   AEGIS_MM_CLIENT_ID=mm-1 \
   AEGIS_MM_SUBACCOUNT=1 \
   AEGIS_MM_SIGNING_KEY_HEX=<32-byte-seed-hex> \
   mm-client
   ```
   Use `AEGIS_MM_MARKET_JSON=/path/states.json` to drive recorded
   `MarketState[]` instead of the built-in three-tick demo.

## Residual risks / not claimed

- **Decision-level parity only.** The backtest's fill model is not replayed by
  the external client; E2E fills run through the Gateway/sequencer but are not
  compared against backtest PnL.
- **No live market-data connector.** The binary reads JSON or a built-in demo.
  Wiring the Stage 6 indexer/WS feed (or a venue feed) is deployment work.
- **Inventory is a caller-supplied view.** The demo uses a flat/env-provided
  inventory; it does not yet reconcile positions from the indexer.
- **Gateway still writes its local WAL.** Stage 7's Raft cluster is not wired
  into the Gateway write path, so this client's orders are replicated only as
  far as the single-process sequencer. See `STAGE_7_RAFT.md`.
- **Duplicate semantics are nonce-based.** A `409` proves the nonce was
  consumed, not that the order is resting; the client stops replaying but does
  not yet reconcile the order's final state from the indexer.
- **No authenticated operator/API for deposits** in this client. Funding is an
  operator/sequencer action in the paper setup.
- **dYdX venue adapter is not implemented.** GAP row 43 remains a future
  optional adapter.
