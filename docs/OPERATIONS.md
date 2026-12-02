# Operations

Everything you need to run the binaries, configure them, and read their
output. Configuration is read from a TOML file passed with `--config` (or the
`LQ_CONFIG` environment variable). Every binary falls back to `EngineConfig`
defaults when no file is given.

## Configuration reference

The single `EngineConfig` schema (TOML) drives all binaries. Unknown fields
are ignored; missing fields default.

```toml
mode = "paper"            # Default. "live" enables only the gated Jupiter SOL/USDC path.

symbols = ["BTC-USDT"]
venues = ["paper", "simulated"]   # Live CEX venues are not enabled.

[paper]
base_latency_ms = 2.0
latency_jitter_ms = 1.0
fill_fraction = 0.8       # P(maker fill) when the book crosses a resting order
fee_rate_bps = 2.5        # taker fee
maker_rebate_bps = 0.5    # maker rebate (negative fee)
slippage_bps = 1.0
partial_fill_prob = 0.3
partial_fill_fraction = 0.5
reject_prob = 0.001       # forced to 0 in backtests (determinism)
queue_position = 0.5
depth_levels = 10

[strategy.market_making]
enabled = true
half_spread_bps = 5.0
min_spread_bps = 2.0
max_spread_bps = 30.0
quote_qty = 0.01
inventory_target_qty = 0.0
inventory_max_qty = 0.5
skew_exponent = 1.0
quote_refresh_ms = 250
vol_scale_half_spread = true

[risk]
max_position_qty = 1.0
max_order_qty = 0.1
max_open_orders = 50
max_notional = 100000
max_daily_loss = 1000
max_order_rate_per_sec = 20.0
max_exposure_per_venue = 100000
max_price_deviation_bps = 100.0
stale_market_ms = 5000
kill_switch_on_stale = true
kill_switch_on_reconnect = true

[telemetry]
log_level = "info"        # trace | debug | info | warn | error
metrics_bind = "0.0.0.0:9100"
json_logs = false

[api]
bind = "0.0.0.0:8080"
token = ""                # optional: require Authorization: Bearer <token>

[persistence]
enabled = false
postgres_url = "postgres://USER:PASSWORD@localhost:5432/liquidity"
redis_url = "redis://localhost:6379"

[market_data]
ws_reconnect_base_ms = 500
ws_reconnect_max_ms = 30000
ping_interval_ms = 15000
stale_after_ms = 5000
```

## Binaries

| Binary | Starts | Exits when |
|---|---|---|
| `trading-engine` | feeds, engine loop, API, metrics | ctrl-c |
| `market-data-service` | live feeds + persistence + metrics | ctrl-c |
| `simulate` | synthetic feeds + paper matching + metrics | ctrl-c |
| `api-server` | control-plane API + metrics | ctrl-c |
| `backtest` | runs a backtest, prints summary, exits | run finishes |

### `backtest`

```
backtest --events 20000 --seed 13 [--config path.toml] [--json]
         [--out result.json] [--csv equity.csv]
```

Options: `--config` (TOML, or `LQ_CONFIG`), `--events`, `--seed`, `--json`
(emit the result as JSON), `--out <file>` (write the JSON result; implies
`--json`), `--csv <file>` (write the equity curve as `events,equity` rows).

Output (or JSON with `--json`/`--out`): events seen, orders placed,
rejections (with a per-reason-code breakdown), open orders at end, fills,
round-trip trades, win rate, total fees, net PnL, max drawdown, annualized
Sharpe, final equity. Runs are deterministic: the paper venue is created with
rejection disabled, latency off, publishing bypassed (fills are applied
synchronously), and a seeded RNG, so identical inputs produce byte-identical
results.

## Control-plane API

Served by `trading-engine` and `api-server`:

| Method | Path | Meaning |
|---|---|---|
| GET | `/healthz` | liveness probe |
| GET | `/api/v1/state` | aggregate snapshot |
| GET | `/api/v1/positions` | per-venue positions |
| GET | `/api/v1/inventory` | per-symbol net inventory |
| GET | `/api/v1/orders` | order history |
| GET | `/api/v1/market-state` | latest `MarketState` per venue/symbol |
| GET | `/api/v1/risk` | risk status + halt reason |
| POST | `/api/v1/solana/swap/quote` | quote one bounded SOL/USDC Jupiter swap |
| POST | `/api/v1/solana/swap` | submit a quoted SOL/USDC Jupiter swap |
| POST | `/api/v1/control/start` | start strategies |
| POST | `/api/v1/control/stop` | stop strategies + cancel all |
| POST | `/api/v1/control/reset` | release kill switch |
| POST | `/api/v1/control/kill` | engage kill switch (body `{"reason": "..."}`) |

### Authentication

If `api.token` is set (or `LQ_API_TOKEN` / `API_TOKEN` is set, which overrides
it), every `/api/*` endpoint requires an
`Authorization: Bearer <token>` header; requests without a valid token get
`401`. `GET /healthz` (liveness probe) and CORS preflight `OPTIONS` requests
are always exempt, so load balancers and the web dashboard keep working.

## Gated Solana live execution

The only live venue wired into `trading-engine` is Jupiter Swap API v2 for
SOL/USDC. It supports the automatic inventory rebalancer and a separate,
authenticated manual quote-and-confirm swap interface; it is not a CEX market
maker or a Raydium executor. The engine refuses live startup unless all of
these conditions hold:

- The TOML config sets `mode = "live"` and does not configure live CEX venues.
- `AEGIS_SOLANA_LIVE_EXECUTION=true` and at least one separate action opt-in:
  `AEGIS_SOLANA_REBALANCE_ENABLED=true` for automatic rebalancing or
  `AEGIS_SOLANA_MANUAL_SWAPS_ENABLED=true` for user-confirmed swaps. All flags
  default to `false`; enabling manual swaps alone does not start rebalancing.
- `AEGIS_SOLANA_PRIVATE_KEY` and `AEGIS_SOLANA_JUPITER_API_KEY` are valid.
- A non-empty API bearer token is configured, so Start/Stop/Kill controls are
  authenticated.
- `LQ_PERSISTENCE_ENABLED=true` and PostgreSQL migrations succeed. Each trade's
  notional is reserved against the UTC daily cap before signing/submission.
- Per-trade and daily caps are set explicitly. Automatic rebalancing also
  requires target allocation and trigger deviation. Amounts ending in
  `_USDC_MICRO` are six-decimal USDC units.

The engine remains stopped until the authenticated Start control is used. It
does not submit a transaction at boot. Manual swaps also require the engine to
be started, a clear kill switch, sufficient token balance, and no unresolved
attempt. The dashboard obtains a fresh quote and requires a separate
confirmation before submission. Manual and automatic swaps share the same
per-trade and UTC daily USDC caps and are serialized against one another.
The quote request body is `{"side":"buy","amount":"10"}` (or `"sell"` with a
SOL amount). Submit the quote's `minimum_output_base_units` as
`minimum_output_amount` to `/api/v1/solana/swap`; the engine re-quotes and
rejects execution if the displayed minimum is no longer achievable.

An unknown submission outcome engages the kill switch; the attempt and
signature are durably recorded, and any `pending`/`unknown` attempt blocks
startup and later Start requests until it is independently reconciled. Never
clear such a record without checking the signature and repairing local position
state. Neither live path has been verified with a mainnet transaction.

Yellowstone Geyser is an independent monitor of processed transactions, not a
market signal or a global pending-transaction feed. Configure
`AEGIS_SOLANA_GEYSER_ENDPOINT` and the optional `AEGIS_SOLANA_GEYSER_TOKEN`;
the token is sent through Yellowstone's `x-token` authentication header. The
live Geyser transport runs on Unix deployment targets; the local Windows build
can validate settings but remains offline.

## Metrics

Every binary exposes Prometheus metrics at `telemetry.metrics_bind` (`/metrics`):

- `lq_market_events_total{kind}` — market events by kind
- `lq_execution_events_total{kind}` — execution events by kind
- `lq_fills_total{venue}`, `lq_fees_total{venue}`
- `lq_latency_ns{stage}` — pipeline latency histogram
- `lq_open_orders{venue}`, `lq_net_position{venue,symbol}`,
  `lq_inventory_qty{symbol}`, `lq_realized_pnl{symbol}`
- `lq_halted`, `lq_strategy_running`
- `lq_topic_published_total{topic}`, `lq_topic_dropped_total{topic}`,
  `lq_topic_no_subscribers_total{topic,subscribers}`

A Prometheus + Grafana stack is included in `docker/docker-compose.yml`.

## Runbook

- **No fills in a live paper run.** Quotes refresh every `quote_refresh_ms`
  (default 250 ms). A refresh cancels and re-places; the synthetic book rarely
  crosses a quoted price within that window. This is expected behaviour, not a
  bug. Use `backtest` with a crafted sequence to see fills
  (`crates/backtest` `fills_when_book_crosses_quote` test).
- **"there is no reactor running".** `EventBus::new()` must be called inside a
  Tokio runtime. Application code always is; tests must use `#[tokio::test]`.
- **Feed goes stale / reconnects.** `lq_risk` halt switches engage if
  `kill_switch_on_stale` / `kill_switch_on_reconnect` are enabled. Recover by
  POSTing `control/reset` after the feed resyncs.
- **Order rate limit.** `risk.max_order_rate_per_sec` counts order
  submissions per second. A quote refresh places 2 orders per refresh; with
  `quote_refresh_ms = 250` that is 8 orders/s — under the default 20/s.

## Environment variables

Every config field can be overridden by `LQ_<SECTION>_<KEY>` or
`LQ_<KEY>`-style variables (`EngineConfig::from_toml_with_env`); the notable
ones are:

| Variable | Overrides | Meaning |
|---|---|---|
| `LQ_CONFIG` | — | path to the TOML config for any binary |
| `API_TOKEN` | `[api] token` | bearer token required by the control-plane API |
| `LQ_BACKTEST_OUT` | `--out` | default JSON output file for `backtest` |
| `LQ_BACKTEST_JSON` | `--json` | emit backtest JSON |
