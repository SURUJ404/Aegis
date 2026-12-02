//! Paper-only external market-making client.
//!
//! Reads a sequence of market states (JSON, or a built-in demo), plans quotes
//! with the same `MarketMakingStrategy` the backtest uses, signs every command
//! with Ed25519, and submits it to the authenticated Gateway. There is no venue
//! adapter and no live switch in this binary.
//!
//! Environment:
//!
//! | Variable | Default | Meaning |
//! |---|---|---|
//! | `AEGIS_MM_GATEWAY_URL` | `http://127.0.0.1:8080` | Gateway base URL |
//! | `AEGIS_MM_CLIENT_ID` | `mm-1` | registered client id |
//! | `AEGIS_MM_SIGNING_KEY_HEX` | paper demo seed | 32-byte Ed25519 seed hex |
//! | `AEGIS_MM_SYMBOL` | `BTC-USDT` | market symbol |
//! | `AEGIS_MM_VENUE` | `binance` | market venue |
//! | `AEGIS_MM_SUBACCOUNT` | `0` | subaccount that owns the orders |
//! | `AEGIS_MM_INVENTORY_QTY` | `0` | strategy inventory (paper view) |
//! | `AEGIS_MM_MARKET_JSON` | built-in demo | file containing `MarketState[]` |
//! | `AEGIS_MM_HALF_SPREAD_BPS` | strategy default | quote half-spread |
//! | `AEGIS_MM_QUOTE_QTY` | strategy default | base quantity per leg |
//! | `AEGIS_MM_INVENTORY_MAX_QTY` | strategy default | inventory cap |
//! | `AEGIS_MM_REFRESH_MS` | strategy default | quote refresh throttle |
//! | `AEGIS_MM_SESSION_SEED` | `1` | deterministic order-id seed |
//!
//! The operator registers the printed public key through `POST /control/clients`
//! and funds the subaccount before running. The binary never places live orders.

use std::sync::Arc;

use anyhow::{Context, Result};
use lq_core::config::MarketMakingConfig;
use lq_core::models::{Inventory, MarketRegime, MarketState};
use lq_mm_client::{
    ClientConfig, ClientSigner, GatewayClient, MmRunner, QuotePlanner, SystemClock,
};
use lq_sequencer::MarketId;
use lq_strategy::MarketMakingStrategy;
use lq_types::{Exchange, Symbol, TimestampMs};
use rust_decimal::Decimal;
use tracing_subscriber::EnvFilter;

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}

fn env_parse<T: std::str::FromStr>(name: &str, default: T) -> T {
    std::env::var(name)
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(default)
}

fn demo_states(symbol: Symbol, venue: Exchange, start_ms: u64) -> Vec<MarketState> {
    (0..3)
        .map(|i| {
            let mid = Decimal::from(100 + i);
            MarketState {
                venue,
                symbol: symbol.clone(),
                event_ts: TimestampMs(start_ms + i as u64 * 100),
                best_bid: mid - Decimal::new(1, 1),
                best_ask: mid + Decimal::new(1, 1),
                mid,
                spread: Decimal::new(2, 1),
                spread_bps: 20.0,
                orderbook_imbalance: 0.0,
                microprice: mid,
                vwap: mid,
                depth_bid: Decimal::from(5),
                depth_ask: Decimal::from(5),
                num_bid_levels: 10,
                num_ask_levels: 10,
                buy_volume: Decimal::ONE,
                sell_volume: Decimal::ONE,
                trade_intensity: 1.0,
                realized_volatility: 0.0001,
                price_impact_estimate: 0.0,
                regime: MarketRegime::Normal,
                stale: false,
            }
        })
        .collect()
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let client_id = env_or("AEGIS_MM_CLIENT_ID", "mm-1");
    let mut mm = MarketMakingConfig::default();
    mm.half_spread_bps = env_parse("AEGIS_MM_HALF_SPREAD_BPS", mm.half_spread_bps);
    mm.quote_qty = env_parse("AEGIS_MM_QUOTE_QTY", mm.quote_qty);
    mm.inventory_max_qty = env_parse("AEGIS_MM_INVENTORY_MAX_QTY", mm.inventory_max_qty);
    mm.quote_refresh_ms = env_parse("AEGIS_MM_REFRESH_MS", mm.quote_refresh_ms);

    let symbol: Symbol = env_or("AEGIS_MM_SYMBOL", "BTC-USDT")
        .parse()
        .context("AEGIS_MM_SYMBOL")?;
    let venue: Exchange = env_or("AEGIS_MM_VENUE", "binance")
        .parse()
        .context("AEGIS_MM_VENUE")?;
    let market = MarketId::new(venue, symbol.clone());
    let subaccount: u64 = env_parse("AEGIS_MM_SUBACCOUNT", 0u64);

    let signer = match std::env::var("AEGIS_MM_SIGNING_KEY_HEX") {
        Ok(hex) => ClientSigner::from_secret_hex(client_id.clone(), &hex)?,
        Err(_) => {
            tracing::warn!("AEGIS_MM_SIGNING_KEY_HEX unset; using a deterministic PAPER demo key");
            ClientSigner::from_seed(client_id.clone(), [0x42; 32])
        }
    };
    tracing::info!(
        client_id = %signer.client_id(),
        public_key = %signer.public_key_hex(),
        "register this public key with POST /control/clients"
    );

    let client_cfg = ClientConfig {
        base_url: env_or("AEGIS_MM_GATEWAY_URL", "http://127.0.0.1:8080"),
        path: env_or("AEGIS_MM_PATH", "/v1/orders"),
        max_attempts: env_parse("AEGIS_MM_MAX_ATTEMPTS", 3u32),
        retry_backoff_ms: env_parse("AEGIS_MM_RETRY_BACKOFF_MS", 50u64),
        request_timeout_ms: env_parse("AEGIS_MM_REQUEST_TIMEOUT_MS", 2_000u64),
    };
    let client = GatewayClient::new(client_cfg, signer, Arc::new(SystemClock))
        .context("constructing gateway client")?;

    let planner = QuotePlanner::new(
        market,
        client_id,
        subaccount,
        MarketMakingStrategy::new(symbol.clone(), venue, mm),
        env_parse("AEGIS_MM_SESSION_SEED", 1u128),
    );
    let mut runner = MmRunner::new(planner, client);

    let states: Vec<MarketState> = match std::env::var("AEGIS_MM_MARKET_JSON") {
        Ok(path) => {
            let raw = std::fs::read(&path)
                .with_context(|| format!("reading market states from {path}"))?;
            serde_json::from_slice(&raw).context("parsing MarketState[] JSON")?
        }
        Err(_) => demo_states(symbol.clone(), venue, 1_000),
    };

    let inventory = Inventory {
        symbol: symbol.clone(),
        net_qty: env_parse("AEGIS_MM_INVENTORY_QTY", Decimal::ZERO),
        avg_entry: Decimal::ZERO,
        realized_pnl: Decimal::ZERO,
        event_ts: TimestampMs(0),
    };

    for (i, state) in states.iter().enumerate() {
        let report = runner.on_market_state(state, Some(&inventory)).await;
        println!(
            "tick {i}: {:?} planned={} live={}",
            report.action, report.planned_orders, report.live_orders
        );
        for outcome in &report.outcomes {
            println!("  {outcome:?}");
        }
        if report
            .outcomes
            .iter()
            .any(|o| matches!(o, lq_mm_client::SubmitOutcome::Retryable { .. }))
        {
            tracing::warn!("some commands had an unknown outcome after retry exhaustion");
        }
    }

    println!("stats: {:?}", runner.stats());
    Ok(())
}
