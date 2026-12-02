# Stage 6 Design Note: Durable Event Stream and Indexer

**Status:** implemented and unit/API-tested; **real-broker integration not yet
executed in this environment** (Docker daemon unavailable)

**Scope:** ordered durable events for orders, fills, positions, funding and
sequence; a separate read-path indexer with checkpoint/restart recovery,
REST + WebSocket APIs, dashboard wiring, and lag/error metrics. The indexer is
not imported by the state machine or the matching path.

## Position on the money path

```
Gateway (client auth)                    ┌──────────── read path ────────────┐
   │                                     │                                    │
   ▼                                     │                                    │
Sequencer<PerpsState>                    │                                    │
   │ 1. assign global/market sequence    │                                    │
   │ 2. WAL append (durable)             │                                    │
   │ 3. deterministic apply              │                                    │
   │ 4. build IndexEventEnvelope         │                                    │
   ▼                                     │                                    │
EventSink (non-blocking enqueue) ────────┼──► Kafka/Redpanda ──► lq-indexer ──► Postgres checkpoint
                                         │       (1 partition)      │          REST /v1/*
                                         │                          └────────► WS /v1/ws
                                         │                                    │
                                         └────────────────────────────────────┘
```

Ordering of guarantees:

1. The WAL append and state-machine apply happen **before** any event is built
   or published.
2. `EventSink::publish` is called while holding the gateway's sequencer mutex
   but is **non-blocking**: `KafkaPublisher` only `try_send`s onto a bounded
   channel. A full queue or a down broker is logged/counted and never rolls
   back or blocks an admitted command.
3. If publishing is lost (broker down, queue full, process crash between WAL
   and produce), the indexer is stale/ahead-free but cannot corrupt trading
   state. Rebuilding the read model from a later offset is safe because the
   projection treats order snapshots as lifecycle updates and duplicates as
   no-ops.

## Event schema

The wire schema lives in `lq_sequencer::events` (not in the indexer) so both
the gateway and the indexer share one definition and there is no dependency
cycle. `INDEX_EVENT_VERSION = 1`.

`IndexEventEnvelope` contains the authoritative sequenced `LogEntry` plus
self-contained deltas produced by that entry:

| Field | Meaning |
|---|---|
| `entry` | global/market sequence, market, `ts_ms`, full command |
| `orders` | full snapshot of every touched order (placement fields + lifecycle) |
| `fills` | executed trades with taker/maker order ids **and subaccounts**, fees |
| `positions` | post-entry position/cash snapshot per touched `(subaccount, market)` |
| `funding` | rate and zero-sum per-subaccount payments |
| `transfers` | deposit/withdraw amount and resulting collateral |
| `liquidations`, `adl` | liquidation and auto-deleverage effects |
| `oracle`, `rejections`, `margin_flags` | published prices, rejected commands, risk flags |
| `state_hash` | canonical state hash after applying `entry` |

Two attribution details matter for correctness:

- Fills were extended with `taker_subaccount`/`maker_subaccount` on
  `ApplyOutput::Fill`. The CLOB has no subaccount concept and emits `0`; the
  perps composition rewrites both fields while `order_owner` is still known,
  before outputs leave `apply`.
- Terminal orders are removed from the state machine's owner map. The envelope
  therefore derives attribution from the entry's place/replace payload and
  from the fill outputs, and the projection preserves the immutable placement
  fields (`subaccount`, price, quantity) when later snapshots only advance the
  lifecycle (`filled_quantity`, `status`, `updated_ts_ms`).

## Indexer behavior

`lq-indexer` is a deterministic fold over envelopes ordered by `global_seq`.

| Condition | Behavior |
|---|---|
| duplicate `global_seq` (Kafka redelivery) | ignored, offset advances, no state change |
| `global_seq` gap | hard error; consumer stops (fail closed) rather than serve a hole |
| per-market sequence gap | hard error (fail closed) |
| unknown schema version | hard error (fail closed) |
| malformed record | counted as an error, offset advances past it; a real gap still surfaces on the next envelope |
| transient broker error | retried with a short backoff; error metric incremented |

A checkpoint is `(next Kafka offset, full projection)`, written after every
record. Restart loads the checkpoint and resumes exactly at the committed
offset without re-reading history, and without ever serving a half-applied
projection. Postgres uses one row per checkpoint key with an upsert; the
in-memory store is used when `AEGIS_POSTGRES_URL` is unset (tests/demo).

### REST and WebSocket

| Route | Purpose |
|---|---|
| `GET /healthz`, `/v1/health` | liveness |
| `GET /v1/status` | sequence, hash, offsets, lag, counters, counts |
| `GET /v1/sequence` | last sequence, state hash, per-market sequences |
| `GET /v1/orders?subaccount=&market=&limit=` | order read model |
| `GET /v1/orders/{id}` | one order |
| `GET /v1/fills?market=&limit=` | recent fills |
| `GET /v1/positions?subaccount=` | positions/cash snapshots |
| `GET /metrics` | Prometheus metrics (processed, duplicates, errors, gaps, lag, last sequence) |
| `GET /v1/ws` | snapshot on connect, then committed envelopes; `lagged` notice on slow clients |

CORS is permissive because this is a read-only local/paper service.

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `AEGIS_INDEXER_BIND` | `127.0.0.1:8091` | HTTP/WS listen address |
| `AEGIS_KAFKA_BROKERS` | required | comma-separated brokers |
| `AEGIS_KAFKA_TOPIC` | `aegis.events` | single-partition event topic |
| `AEGIS_KAFKA_PARTITION` | `0` | partition to produce/consume |
| `AEGIS_POSTGRES_URL` | unset | checkpoint DB; unset = in-memory (lost on restart) |
| `AEGIS_INDEXER_CHECKPOINT_KEY` | `default` | checkpoint row key |
| `AEGIS_INDEXER_FROM` | `earliest` | first offset when no checkpoint exists |
| `AEGIS_INDEXER_POLL_MS` | `500` | max broker fetch wait |

The gateway uses the same `AEGIS_KAFKA_*` variables for publishing. If
`AEGIS_KAFKA_BROKERS` is unset it runs with no event sink and logs a warning;
trading still works, reads are simply not derived.

`docker/docker-compose.yml` adds a single-node Redpanda, the gateway and the
indexer. The generic `docker/Dockerfile.service` builds either service with
`--build-arg BIN=gateway|indexer`. These are local/dev definitions; they do not
change the paper-only stance of the binaries.

## Dashboard

`web/src/api.ts` adds `IndexerStatus`, `indexerUrl` and `fetchIndexerStatus`.
`EngineApp.tsx` polls `/v1/status` (1.5 s) and renders an `IDX <seq> · <lag>`
chip with the offset, fill count, errors and gaps in its tooltip; it turns
danger-styled on projection errors/gaps and reads `IDX offline` when the
indexer is absent. Set `VITE_INDEXER_URL` when the indexer is on another
origin; otherwise it is proxied on the same origin.

## Test matrix

Executed:

- `cargo test -p lq-indexer` — 6 tests: ordered fold, duplicate idempotency,
  gap/version rejection, restart recovery from checkpoint, stream delivery,
  REST contracts and wire round-trip.
- `cargo test -p lq-perps -p lq-clob -p lq-sequencer -p lq-gateway` — all
  existing tests pass after the `ApplyOutput::Fill` subaccount extension.
  Gateway now also asserts that an admitted command publishes exactly one
  post-commit envelope and that a failing sink never rolls back the WAL/apply.
- `web`: `npm run build` (TypeScript + Vite) passes.
- `docker compose -f docker/docker-compose.yml config --quiet` validates.

Written but **not executed here** (env-gated, skipped when variables are
absent; Docker daemon was unavailable):

- `crates/indexer/tests/kafka_integration.rs`
  - `AEGIS_KAFKA_BROKERS=127.0.0.1:19092 cargo test -p lq-indexer --test kafka_integration`
  - `AEGIS_POSTGRES_URL=postgres://lq:...@127.0.0.1:5432/liquidity` for the
    Postgres checkpoint round-trip.

To run them:

```sh
docker compose -f docker/docker-compose.yml up -d redpanda postgres
AEGIS_KAFKA_BROKERS=127.0.0.1:19092 \
AEGIS_POSTGRES_URL=postgres://lq:change_me_in_production@127.0.0.1:5432/liquidity \
  cargo test -p lq-indexer --test kafka_integration
```

## Residual risks / not claimed

- Real Kafka/Redpanda and Postgres behavior has **not** been demonstrated in
  this environment; only the schema/decoder and in-memory checkpoint paths are
  verified. Treat Stage 6 as code-complete but integration-unvalidated until
  the commands above run green.
- The event sink is fire-and-forget. A broker outage causes permanent index
  lag/gaps; recovery requires rebuilding the projection from the offending
  sequence (the indexer fails closed rather than hiding it). There is no
  automatic backfill from the WAL yet.
- Producer/consumer use one partition by design to preserve total order; this
  is not horizontally scaled.
- WS fan-out is in-process broadcast, not Redis; multi-instance indexers each
  consume independently and would each need their own checkpoint key.
- `AEGIS_INDEXER_FROM=latest` intentionally skips history; with a fresh
  offset a projection will fail on the first non-contiguous envelope unless it
  starts from the true beginning. `earliest` is the correct default.
