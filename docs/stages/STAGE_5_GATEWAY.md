# Stage 5 Design Note: Signed-Order Gateway

**Status:** implemented (paper-only)

**Scope:** client order ingress (`lq-gateway`), the `gateway` binary, edge
validation, Ed25519 authentication, replay/rate limiting, separate operator
authentication, and sequencer handoff. No venue adapter and no live-trading
switch.

## What changed

Before Stage 5 the only order path was in-process strategy → `RiskEngine` →
paper venue, and `lq-gateway` contained **signing primitives only** (CEX
HMAC/Ed25519 request signing). There was no client ingress, no signature
verification, no replay protection and no sequencer integration.

Stage 5 adds the actual edge:

```
External client
   │  SignedCommand { market, auth, command }
   ▼
OrderGateway::admit
   │ 1 key lookup → 2 Ed25519 verify → 3 timestamp window
   │ 4 rate limit → 5 monotonic nonce → 6 schema validation
   ▼
AdmittedCommand
   │ GatewayServer::submit_signed
   ▼
Sequencer<PerpsState>::append  (WAL first, then deterministic apply)
```

Rejected commands are returned to the caller and **never reach the WAL or the
state machine**. The gateway does not know about margin; `lq-perps` remains
the authority for margin/risk decisions inside `apply`.

## Authentication

Two independent credentials:

| Credential | Routes | Purpose |
|---|---|---|
| Client Ed25519 signature inside `SignedCommand` | `/v1/*` | trading authentication |
| Operator bearer `Authorization: Bearer <token>` | `/control/*` | runtime key registration, status |

The operator token cannot submit orders and a valid client signature cannot
call `/control/*`. If no operator token is configured, control routes are
disabled (401), not public.

### Client key format

`AEGIS_GATEWAY_CLIENTS` is a comma-separated list of
`client_id=<hex-encoded Ed25519 public key>` pairs. Public keys only; signing
keys stay with clients. Example (placeholder, not a real key):

```sh
AEGIS_GATEWAY_CLIENTS="mm-demo=001122...aabb"
```

The operator endpoint `POST /control/clients` accepts the same public key in
hex and registers/rotates it at runtime. No secret is ever sent to, stored by,
or logged from the gateway.

### Signed payload

`SignedCommand` carries `market`, `auth { client_id, nonce, ts_ms, signature }`
and `command { place | cancel | replace }`. The signature covers a canonical
JSON object with fixed fields and a protocol domain/version
(`aegis.order.v1`), so signatures cannot be replayed into another protocol,
market, client, nonce or timestamp.

## Edge rules

| Check | Rejection code |
|---|---|
| unknown client id | `unknown_client` |
| malformed / wrong signature | `malformed_signature` / `invalid_signature` |
| `ts_ms` beyond ±`max_clock_skew_ms` | `timestamp_in_future` / `timestamp_stale` |
| fixed-window per-client quota exhausted | `rate_limited` |
| nonce not strictly increasing | `nonce_replay` |
| nil order id / bad client order id | `invalid_order_id` / `invalid_client_order_id` |
| non-positive or over-scale quantity | `invalid_quantity` |
| missing/non-positive price for non-market order | `invalid_price` |
| expiry in the past or beyond max TTL | `invalid_expiration` |
| reserved insurance subaccount | `reserved_subaccount` |
| sequencer error | `sink_rejected` |

Accepted place/replace commands have their `owner` overwritten with the
authenticated `client_id`, so a client cannot spoof another client for
self-trade prevention.

## Configuration

| Variable | Default | Meaning |
|---|---|---|
| `AEGIS_GATEWAY_BIND` | `127.0.0.1:8090` | HTTP/WS listen address |
| `AEGIS_GATEWAY_DATA_DIR` | `data/gateway` | sequencer WAL/snapshot directory |
| `AEGIS_GATEWAY_OPERATOR_TOKEN` | unset | operator bearer; absent = control disabled |
| `AEGIS_GATEWAY_CLIENTS` | empty | `id=hex_public_key,...` |
| `AEGIS_GATEWAY_RATE_LIMIT` | `100` | admitted commands/second/client |

Run:

```sh
cargo run -p gateway --release
```

Endpoints: `POST /v1/orders`, `/v1/orders/cancel`, `/v1/orders/replace`,
`/v1/commands`, `GET /v1/ws`, `GET /control/status`, `POST /control/clients`,
`GET /healthz`.

## Verification

`cargo test -p lq-gateway` — 28 tests:

- signature sign/verify, tampering, malformed signature, key parsing;
- stale/future timestamps;
- nonce replay;
- rate-limit exhaustion and window rollover;
- schema checks (quantity, price, expiry, reserved subaccount, qty cap);
- owner spoofing is overwritten with the authenticated client;
- genuine sequencer integration over HTTP: accepted order advances
  `global_seq`, duplicate nonce returns 409 with no state mutation;
- operator vs client authentication separation (missing/wrong/correct token);
- malformed JSON and invalid signatures do not mutate state;
- operator-only client-key registration.

`cargo build -p gateway` builds the paper-only process.

## Residual risks / not in Stage 5

- No TLS termination in-process; deploy behind a TLS proxy.
- Fixed-window (not token-bucket) rate limiting; per-client only.
- Nonce/timestamp state is in memory. A restart resets nonces to accept any
  value greater than zero; production should persist the high-water mark or
  require the sequencer to enforce uniqueness. Key rotation is operator-driven.
- No operator audit log beyond tracing.
- The gateway writes the sequencer WAL directly; in a multi-node deployment
  Stage 7's consensus layer must own that write path.
