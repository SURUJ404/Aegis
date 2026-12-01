//! Standalone control-plane API server with a unified single-binary demo mode.
//!
//! Serves the engine HTTP API (state, positions, inventory, orders, market
//! state, risk, control, depth, log) plus a live WebSocket stream, and (when
//! `--demo` / `LQ_DEMO_MODE=true`) drives an embedded synthetic market and
//! arena-backed order flow so the whole stack runs with no external feeds,
//! databases or secrets — one binary on a free-tier PaaS.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use clap::Parser;
use lq_api::ApiState;
use lq_core::bus::EventBus;
use lq_core::config::EngineConfig;
use lq_core::event::{ControlEvent, MarketEvent};
use lq_core::models::MarketState;
use lq_core::state::EngineState;
use lq_exchange::spec::InstrumentSpec;
use lq_orderbook::arena::{ArenaOrderBook, Side as ArenaSide};
use lq_orderbook::BookStore;
use lq_simulator::market_gen::{SyntheticDataConfig, SyntheticMarketData};
use lq_telemetry::EngineLatencyTracker;
use lq_types::{Exchange, Qty, Symbol, TimestampMs};
use rust_decimal_macros::dec;

#[derive(Parser)]
#[command(
    name = "api-server",
    about = "Aegis control-plane API & terminal server"
)]
struct Cli {
    /// Path to a TOML config file. Defaults to built-in defaults.
    #[arg(long, env = "LQ_CONFIG")]
    config: Option<String>,

    /// Override the API bind address. `$PORT` takes precedence when set.
    #[arg(long)]
    bind: Option<String>,

    /// Run an embedded market & order-flow simulator for zero-dependency deployment.
    #[arg(long, env = "LQ_DEMO_MODE", default_value_t = false)]
    demo: bool,
}

fn load_config(cli: &Cli) -> anyhow::Result<EngineConfig> {
    let _ = dotenvy::dotenv();
    match &cli.config {
        Some(path) => {
            let text = std::fs::read_to_string(path)?;
            EngineConfig::from_toml_with_env(&text)
                .map_err(|e| anyhow::anyhow!("config parse error: {e}"))
        }
        None => Ok(EngineConfig::default().with_env_overrides()),
    }
}

/// Shared flags the control listener and the demo loop communicate through.
struct DemoControl {
    active: Arc<AtomicBool>,
    /// Bumped on `Reset` so the loop re-seeds its generator and book.
    generation: Arc<AtomicU64>,
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let cfg = load_config(&cli)?;
    lq_telemetry::init_logging(&cfg.telemetry)?;

    let bus = Arc::new(EventBus::new());
    let state = EngineState::new();
    let books = Arc::new(BookStore::new());

    let control = DemoControl {
        active: Arc::new(AtomicBool::new(cli.demo)),
        generation: Arc::new(AtomicU64::new(0)),
    };

    // 1. Control-plane listener: applies Start / Stop / Reset / KillSwitch and
    //    mirrors strategy-running / halt state into the observable EngineState.
    spawn_control_listener(Arc::clone(&bus), state.clone(), &control);

    // 2. Embedded demo engine: synthetic liquidity + arena order flow.
    if cli.demo {
        tracing::info!("demo mode enabled: starting embedded synthetic liquidity loop");
        tokio::spawn(run_demo_loop(
            state.clone(),
            Arc::clone(&books),
            control.active.clone(),
            control.generation.clone(),
        ));
    }

    // 3. Optional Prometheus metrics server (disabled on single-port PaaS hosts).
    let disable_metrics = std::env::var("LQ_DISABLE_METRICS_PORT")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    let metrics = Arc::new(lq_telemetry::Metrics::new());

    let metrics_task = if disable_metrics {
        tracing::info!("metrics server disabled (single-port PaaS mode)");
        None
    } else {
        let metrics_server = lq_telemetry::MetricsServer::new(Arc::clone(&metrics));
        let metrics_bind = cfg.telemetry.metrics_bind.clone();
        Some(tokio::spawn(async move {
            if let Err(e) = metrics_server.serve(&metrics_bind).await {
                tracing::error!(err = %e, "metrics server failed");
            }
        }))
    };

    // 4. Bind precedence: $PORT (Render/Koyeb) > --bind > cfg.api.bind.
    let api_bind = if let Ok(port) = std::env::var("PORT") {
        format!("0.0.0.0:{port}")
    } else {
        cli.bind.clone().unwrap_or_else(|| cfg.api.bind.clone())
    };

    let mut api = ApiState::new(state, Arc::clone(&bus))
        .with_token(cfg.api.token.clone())
        .with_books(Arc::clone(&books))
        .with_metrics(metrics);

    // Serve built frontend from web/dist (or LQ_WEB_DIR override).
    let web_dir_str = std::env::var("LQ_WEB_DIR").unwrap_or_else(|_| cfg.api.web_dir.clone());
    let web_dir = PathBuf::from(&web_dir_str);

    if web_dir_str.is_empty() {
        tracing::info!("dashboard: static serving disabled");
    } else if web_dir.join("index.html").is_file() {
        tracing::info!(dir = %web_dir.display(), "dashboard: serving built assets");
        api = api.with_web(web_dir);
    } else {
        tracing::warn!(
            dir = %web_dir.display(),
            "dashboard: index.html missing; serving API only"
        );
    }

    let app = lq_api::build_router(api);
    let listener = tokio::net::TcpListener::bind(&api_bind).await?;
    tracing::info!(bind = %api_bind, demo = cli.demo, "api server listening");

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await?;

    if let Some(task) = metrics_task {
        task.abort();
    }
    Ok(())
}

fn spawn_control_listener(bus: Arc<EventBus>, state: EngineState, control: &DemoControl) {
    let active = Arc::clone(&control.active);
    let generation = Arc::clone(&control.generation);
    tokio::spawn(async move {
        let mut sub = bus.control().subscribe();
        while let Some(event) = sub.recv().await {
            match event {
                ControlEvent::Start => {
                    tracing::info!("control: start");
                    state.set_strategy_running(true);
                    state.risk.write().halted = false;
                    active.store(true, Ordering::Release);
                }
                ControlEvent::Stop => {
                    tracing::info!("control: stop");
                    state.set_strategy_running(false);
                    active.store(false, Ordering::Release);
                }
                ControlEvent::Reset => {
                    tracing::info!("control: reset");
                    state.set_strategy_running(false);
                    {
                        let mut risk = state.risk.write();
                        risk.halted = false;
                        risk.halt_reason = None;
                    }
                    generation.fetch_add(1, Ordering::AcqRel);
                }
                ControlEvent::KillSwitch { reason } => {
                    tracing::warn!(reason = %reason, "control: kill switch engaged");
                    state.set_strategy_running(false);
                    {
                        let mut risk = state.risk.write();
                        risk.halted = true;
                        risk.halt_reason = Some(reason);
                    }
                    active.store(false, Ordering::Release);
                }
            }
        }
    });
}

/// The embedded demo engine. Each 100ms tick:
/// 1. advances the synthetic order book and applies it to the live `BookStore`;
/// 2. exercises the arena-backed execution book (post / match / cancel) and
///    records per-operation latency on the hot path;
/// 3. republishes market microstructure and a latency snapshot into
///    `EngineState`, which the HTTP API and WebSocket stream serve.
async fn run_demo_loop(
    state: EngineState,
    books: Arc<BookStore>,
    active: Arc<AtomicBool>,
    generation: Arc<AtomicU64>,
) {
    let venue = Exchange::Simulated;
    let symbol = Symbol("BTC-USDT-PERP".into());
    let spec = InstrumentSpec::new(dec!(0.1), dec!(0.01));
    books.register(venue, symbol.clone(), spec);

    let mut tracker = EngineLatencyTracker::new();
    let mut gen = SyntheticMarketData::new(venue, symbol.clone(), spec, demo_config());
    let mut arena = ArenaOrderBook::with_capacity(8_192);
    let mut live_ids: VecDeque<u64> = VecDeque::with_capacity(1_024);
    let mut next_id: u64 = 1;
    let mut tick: u64 = 0;
    let mut seen_generation = generation.load(Ordering::Acquire);

    // Establish the initial book before the first client connects.
    publish_event(&books, &gen.initial_snapshot(TimestampMs::now()));

    let mut ticker = tokio::time::interval(Duration::from_millis(100));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        ticker.tick().await;

        // Reset: rebuild the synthetic generator and clear the execution book.
        let current_gen = generation.load(Ordering::Acquire);
        if current_gen != seen_generation {
            seen_generation = current_gen;
            gen = SyntheticMarketData::new(venue, symbol.clone(), spec, demo_config());
            arena = ArenaOrderBook::with_capacity(8_192);
            live_ids.clear();
            next_id = 1;
            publish_event(&books, &gen.initial_snapshot(TimestampMs::now()));
        }

        if !active.load(Ordering::Acquire) {
            continue;
        }

        tick = tick.wrapping_add(1);
        let now = TimestampMs::now();

        // 1. Synthetic market data -> live book.
        for event in gen.next_events(now) {
            publish_event(&books, &event);
        }

        // 2. Arena-backed order flow, timed on the hot path.
        if let Some(book) = books.book(venue, &symbol) {
            if let (Some(best_bid), Some(best_ask)) = (book.best_bid(), book.best_ask()) {
                let bid_tick = spec.to_ticks(best_bid).max(1);
                let ask_tick = spec.to_ticks(best_ask).max(1);
                let started = Instant::now();

                // Rest fresh liquidity either side of the touch.
                for level in 0..2u64 {
                    if let Some(_idx) =
                        arena.post(next_id, ArenaSide::Bid, bid_tick.saturating_sub(level), 10)
                    {
                        live_ids.push_back(next_id);
                    }
                    next_id += 1;
                    if let Some(_idx) =
                        arena.post(next_id, ArenaSide::Ask, ask_tick.saturating_add(level), 10)
                    {
                        live_ids.push_back(next_id);
                    }
                    next_id += 1;
                }

                // Recycle the oldest resting orders to keep the arena bounded.
                while live_ids.len() > 512 {
                    if let Some(old) = live_ids.pop_front() {
                        arena.cancel(old);
                    }
                }

                // Periodic aggressive sweeps consume the touch (matching path).
                if tick.is_multiple_of(4) {
                    arena.match_incoming(ArenaSide::Bid, ask_tick.saturating_add(32), 25);
                }
                if tick.is_multiple_of(7) {
                    arena.match_incoming(ArenaSide::Ask, bid_tick.saturating_sub(32), 25);
                }

                tracker.record_ns(started.elapsed().as_nanos() as u64);
            }

            // 3. Republish microstructure for the dashboard.
            publish_market_state(&state, venue, &symbol, &book);
        }

        // Publish folded latency percentiles every ~250ms.
        if let Some(snapshot) = tracker.maybe_snapshot(250) {
            state.set_latency(snapshot);
        }
    }
}

fn demo_config() -> SyntheticDataConfig {
    SyntheticDataConfig {
        interval_ms: 100,
        seed: 7,
        depth_levels: 12,
        ..SyntheticDataConfig::default()
    }
}

fn publish_event(books: &BookStore, event: &MarketEvent) {
    books.ingest(event);
}

fn publish_market_state(
    state: &EngineState,
    venue: Exchange,
    symbol: &Symbol,
    book: &lq_orderbook::OrderBook,
) {
    let (Some(best_bid), Some(best_ask)) = (book.best_bid(), book.best_ask()) else {
        return;
    };
    if best_ask <= best_bid {
        return;
    }
    let mid = (best_bid + best_ask) / dec!(2);
    let spread = best_ask - best_bid;
    let spread_bps = if mid.is_zero() {
        0.0
    } else {
        (spread / mid * dec!(10_000))
            .to_string()
            .parse::<f64>()
            .unwrap_or(0.0)
    };

    let snap = book.snapshot(20);
    let depth_bid: Qty = snap.bids.iter().map(|l| l.qty).sum();
    let depth_ask: Qty = snap.asks.iter().map(|l| l.qty).sum();
    let total = depth_bid + depth_ask;
    let imbalance = if total.is_zero() {
        0.0
    } else {
        ((depth_bid - depth_ask) / total)
            .to_string()
            .parse::<f64>()
            .unwrap_or(0.0)
    };

    let ms = MarketState {
        venue,
        symbol: symbol.clone(),
        event_ts: TimestampMs::now(),
        best_bid,
        best_ask,
        mid,
        spread,
        spread_bps,
        orderbook_imbalance: imbalance,
        microprice: mid,
        vwap: mid,
        depth_bid,
        depth_ask,
        num_bid_levels: snap.bids.len() as u32,
        num_ask_levels: snap.asks.len() as u32,
        buy_volume: Qty::ZERO,
        sell_volume: Qty::ZERO,
        trade_intensity: 0.0,
        realized_volatility: 0.0,
        price_impact_estimate: 0.0,
        regime: lq_core::models::MarketRegime::Normal,
        stale: false,
    };

    state.market_state.insert((venue, symbol.clone()), ms);
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };

    #[cfg(unix)]
    let terminate = async {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut sigterm) = signal(SignalKind::terminate()) {
            sigterm.recv().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
    tracing::info!("shutdown signal received, draining connections");
}
