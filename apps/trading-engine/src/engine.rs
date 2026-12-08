//! Engine wiring: market data -> book -> analytics -> strategy -> risk ->
//! execution -> position tracking -> observability.
//!
//! The engine runs a single-threaded event loop over the market, execution and
//! control topics. Strategies are pure and owned by the loop, so their state
//! (quote timing, inventory skew) stays consistent without locks.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use dashmap::DashMap;
use lq_api::ApiState;
use lq_api::{
    SolanaSwapAction, SolanaSwapCommand, SolanaSwapError, SolanaSwapQuote, SolanaSwapReceipt,
    SolanaSwapReply, SolanaSwapSide,
};
use lq_core::bus::EventBus;
use lq_core::config::{EngineConfig, Mode};
use lq_core::event::{ControlEvent, ExecutionEvent, FeedStatus, MarketEvent};
use lq_core::models::{LatencyMeasurement, LatencyStage, Order, StrategyDecision};
use lq_core::state::EngineState;
use lq_exchange::spec::InstrumentSpec;
use lq_execution::paper::PaperExecutionVenue;
use lq_execution::positions::PositionManager;
use lq_execution::venue::{ExecutionVenue, VenueError};
use lq_execution::{ApprovedOrder, OrderStateMachine};
use lq_market_data::adapters::{binance, bybit, okx};
use lq_market_data::ws_client::{run_ws, WsConfig};
use lq_orderbook::analytics::{AnalyticsConfig, MarketStateEngine};
use lq_orderbook::engine::BookStore;
use lq_persistence::{PersistenceSink, PostgresStore, RedisHotStateSink, SolanaAttemptOutcome};
use lq_risk::{RiskDecision, RiskEngine};
use lq_sequencer::{EntryPayload, FillCmd, FillLiquidity, LogEntry, MarketId, PlaceOrderCmd, Wal};
use lq_simulator::{SimulatedFeed, SyntheticDataConfig};
use lq_solana_execution::{
    InventoryRebalanceConfig, ManualSwapConfig, OrderIntent, SolanaExecError,
    SolanaInventoryRebalancer, SolanaLiveExecutor, USDC_MINT, WSOL_MINT,
};
use lq_solana_mempool::{run_transaction_feed, SolanaGeyserConfig, SolanaMempool};
use lq_solana_types::{SolanaMarketId, SolanaProgram};
use lq_strategy::{MarketMakingStrategy, StrategyEngine};
use lq_telemetry::{Metrics, MetricsServer};
use lq_types::{Exchange, OrderStatus, OrderType, Side, Symbol, TimestampMs};
use rust_decimal_macros::dec;

/// Append-only sequencer log writer backing `GET /api/v1/log`.
///
/// The WAL is a read-model of the engine's order flow (accepted places,
/// venue fills, cancels/expiries) — sequence numbers are assigned here and
/// stay gap-free across restarts. The state machines are never touched; they
/// replay from this file on the read side.
struct WalWriter {
    wal: Wal,
    next_seq: u64,
    market_seqs: BTreeMap<MarketId, u64>,
}

impl WalWriter {
    fn open(path: impl AsRef<Path>) -> Result<Self, lq_sequencer::WalError> {
        let wal = Wal::open(path)?;
        let existing = Wal::read_all(wal.path())?;
        let mut next_seq = 1u64;
        let mut market_seqs = BTreeMap::new();
        for e in &existing {
            next_seq = next_seq.max(e.global_seq.saturating_add(1));
            let slot = market_seqs.entry(e.market.clone()).or_insert(0u64);
            *slot = (*slot).max(e.market_seq);
        }
        Ok(Self {
            wal,
            next_seq,
            market_seqs,
        })
    }

    fn append(&mut self, market: MarketId, ts_ms: u64, payload: EntryPayload) {
        let market_seq = self.market_seqs.get(&market).copied().unwrap_or(0) + 1;
        let entry = LogEntry {
            global_seq: self.next_seq,
            market_seq,
            market: market.clone(),
            ts_ms,
            payload,
        };
        match self.wal.append(&entry) {
            Ok(()) => {
                self.market_seqs.insert(market, market_seq);
                self.next_seq += 1;
            }
            Err(e) => tracing::warn!(err = %e, "wal append failed; seq not advanced"),
        }
    }
}

fn wal_append(wal: &mut Option<WalWriter>, market: MarketId, ts_ms: u64, payload: EntryPayload) {
    if let Some(w) = wal {
        w.append(market, ts_ms, payload);
    }
}

/// Record venue-side lifecycle events in the WAL. Runs before
/// `apply_execution_event` so order lookups always see a live entry.
fn wal_append_exec(wal: &mut Option<WalWriter>, event: &ExecutionEvent, state: &EngineState) {
    let Some(w) = wal.as_mut() else {
        return;
    };
    match event {
        ExecutionEvent::Fill(f) => {
            let payload = EntryPayload::Fill(FillCmd {
                order_id: f.order_id,
                price: f.price,
                quantity: f.qty,
                fee: f.fee,
                // The engine's own orders are quotes (makers); the fee value
                // is carried through from the venue event.
                liquidity: FillLiquidity::Maker,
            });
            w.append(
                MarketId::new(f.venue, f.symbol.clone()),
                f.event_ts.as_u64(),
                payload,
            );
        }
        ExecutionEvent::Cancelled {
            order_id,
            venue,
            ts,
        }
        | ExecutionEvent::Expired {
            order_id,
            venue,
            ts,
        } => {
            if let Some(order) = state.orders.get(order_id) {
                w.append(
                    MarketId::new(*venue, order.symbol.clone()),
                    ts.as_u64(),
                    EntryPayload::CancelOrder {
                        order_id: *order_id,
                    },
                );
            }
        }
        _ => {}
    }
}

/// Entry point: build every component and run the event loop.
pub async fn run(cfg: EngineConfig) -> anyhow::Result<()> {
    let rebalancer_config = InventoryRebalanceConfig::from_env()?;
    let manual_swap_config = ManualSwapConfig::from_env()?;
    let live_solana_enabled = rebalancer_config.is_some() || manual_swap_config.is_some();
    if cfg.mode == Mode::Live {
        if !live_solana_enabled {
            anyhow::bail!("live mode requires an explicitly enabled Solana live execution path");
        }
        if cfg.venues.iter().any(|venue| venue.is_live()) {
            anyhow::bail!(
                "live CEX venues are not enabled; configure only paper/simulated venues for Solana live mode"
            );
        }
        if !cfg
            .api
            .token
            .as_deref()
            .is_some_and(|token| !token.trim().is_empty())
        {
            anyhow::bail!("live mode requires API_TOKEN or LQ_API_TOKEN");
        }
        if !cfg.persistence.enabled {
            anyhow::bail!("live mode requires LQ_PERSISTENCE_ENABLED=true");
        }
    } else if live_solana_enabled {
        anyhow::bail!("Solana live execution requires mode = \"live\"");
    }
    let solana_executor = if live_solana_enabled {
        Some(Arc::new(SolanaLiveExecutor::from_env()?))
    } else {
        None
    };
    let solana_rebalancer = rebalancer_config.map(|config| {
        let executor = solana_executor
            .as_ref()
            .expect("an enabled rebalancer always has a live executor");
        Arc::new(SolanaInventoryRebalancer::new(Arc::clone(executor), config))
    });
    let (solana_swap_tx, mut solana_swap_rx) = tokio::sync::mpsc::channel(8);
    let live_execution_lock = Arc::new(tokio::sync::Mutex::new(()));

    let bus = Arc::new(EventBus::new());
    let state = EngineState::new();
    let metrics = Arc::new(Metrics::new());

    let books = Arc::new(BookStore::new());
    let analytics: DashMap<(Exchange, Symbol), MarketStateEngine> = DashMap::new();
    let venues: DashMap<Exchange, Arc<PaperExecutionVenue>> = DashMap::new();
    let mut strategies = StrategyEngine::new();
    let risk = Arc::new(RiskEngine::new(cfg.risk.clone(), state.clone()));
    let mut handles: Vec<tokio::task::JoinHandle<()>> = Vec::new();
    let solana_mempool = SolanaMempool::default();
    if let Some(geyser_config) = SolanaGeyserConfig::from_env()? {
        tracing::info!(
            program_filter_count = geyser_config.program_filters.len(),
            "starting Solana processed transaction monitor"
        );
        let feed_mempool = solana_mempool.clone();
        handles.push(tokio::spawn(async move {
            run_transaction_feed(geyser_config, feed_mempool).await;
        }));
    } else {
        tracing::info!(
            "Solana transaction monitor disabled; configure AEGIS_SOLANA_GEYSER_ENDPOINT"
        );
    }

    // Wire one instrument pair per configured venue.
    for symbol_str in &cfg.symbols {
        let symbol: Symbol = symbol_str.parse()?;
        for &venue in &cfg.venues {
            let spec = InstrumentSpec::new(dec!(0.1), dec!(0.01));
            books.register(venue, symbol.clone(), spec);
            analytics.insert(
                (venue, symbol.clone()),
                MarketStateEngine::new(venue, symbol.clone(), spec, AnalyticsConfig::default()),
            );
            let paper = Arc::new(PaperExecutionVenue::with_seed(
                venue,
                cfg.paper.clone(),
                Arc::clone(&bus),
                42,
                true,
            ));
            venues.insert(venue, paper);
            if cfg.mode != Mode::Live {
                strategies.register(Box::new(MarketMakingStrategy::new(
                    symbol.clone(),
                    venue,
                    cfg.strategy.market_making.clone(),
                )));
            }
        }
    }

    // Keep metrics on the API port for single-port PaaS deployments.
    let disable_metrics_port = std::env::var("LQ_DISABLE_METRICS_PORT")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false);
    if !disable_metrics_port {
        let metrics_bind = cfg.telemetry.metrics_bind.clone();
        let server = MetricsServer::new(Arc::clone(&metrics));
        handles.push(tokio::spawn(async move {
            if let Err(e) = server.serve(&metrics_bind).await {
                tracing::error!(err = %e, "metrics server failed");
            }
        }));
    }

    // Sequencer WAL: read-model of the order flow for GET /api/v1/log.
    let wal_path = PathBuf::from(&cfg.data_dir).join("wal.log");
    let mut wal_writer = match WalWriter::open(&wal_path) {
        Ok(w) => Some(w),
        Err(e) => {
            tracing::warn!(
                err = %e,
                path = %wal_path.display(),
                "wal unavailable; /api/v1/log serves an empty log"
            );
            None
        }
    };

    // Control-plane API + the built dashboard (web/dist), so one origin
    // serves the UI and the API it polls.
    {
        let api_bind = cfg.api.bind.clone();
        let mut api = ApiState::new(state.clone(), Arc::clone(&bus))
            .with_token(cfg.api.token.clone())
            .with_books(Arc::clone(&books))
            .with_wal(&wal_path)
            .with_metrics(Arc::clone(&metrics))
            .with_solana_mempool(solana_mempool);
        if manual_swap_config.is_some() {
            api = api.with_solana_swaps(solana_swap_tx.clone());
        }
        let web_dir = PathBuf::from(&cfg.api.web_dir);
        if cfg.api.web_dir.is_empty() {
            tracing::info!("dashboard: static serving disabled (api.web_dir empty)");
        } else if web_dir.join("index.html").is_file() {
            tracing::info!(dir = %web_dir.display(), "dashboard: serving built assets");
            api = api.with_web(web_dir);
        } else {
            tracing::warn!(
                dir = %web_dir.display(),
                "dashboard: index.html missing; serving the API only (run `npm run build` in web/)"
            );
        }
        let app = lq_api::build_router(api);
        handles.push(tokio::spawn(async move {
            let listener = match tokio::net::TcpListener::bind(&api_bind).await {
                Ok(l) => l,
                Err(e) => {
                    tracing::error!(err = %e, bind = %api_bind, "api server bind failed");
                    return;
                }
            };
            tracing::info!(bind = %api_bind, "api server listening");
            if let Err(e) = axum::serve(listener, app).await {
                tracing::error!(err = %e, "api server failed");
            }
        }));
    }

    // Periodic metrics refresh from shared state + bus stats.
    {
        let metrics_state = state.clone();
        let metrics_bus = Arc::clone(&bus);
        let metrics_refresh = Arc::clone(&metrics);
        handles.push(tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            loop {
                tick.tick().await;
                metrics_refresh.observe_state(&metrics_state);
                metrics_refresh.observe_bus(&metrics_bus);
            }
        }));
    }

    // Subscribe before spawning feeds so the boot snapshot is not missed.
    let mut market_sub = bus.market().subscribe();
    let mut exec_sub = bus.execution().subscribe();
    let mut ctrl_sub = bus.control().subscribe();
    let mut running = false;

    // Market data feeds.
    for symbol_str in &cfg.symbols {
        let symbol: Symbol = symbol_str.parse()?;
        for &venue in &cfg.venues {
            let spec = InstrumentSpec::new(dec!(0.1), dec!(0.01));
            match venue {
                Exchange::Paper | Exchange::Simulated => {
                    let feed = SimulatedFeed::new(
                        SyntheticDataConfig {
                            seed: cfg_symbol_seed(&symbol),
                            ..SyntheticDataConfig::default()
                        },
                        venue,
                        symbol.clone(),
                        spec,
                    );
                    handles.push(feed.spawn(Arc::clone(&bus)));
                }
                Exchange::Okx => {
                    let sym = symbol.clone();
                    let feed_bus = Arc::clone(&bus);
                    handles.push(tokio::spawn(async move {
                        if let Err(e) = run_ws(
                            WsConfig {
                                url: okx::OKX_PUBLIC_WS.to_string(),
                                reconnect_base_ms: cfg.market_data.ws_reconnect_base_ms,
                                reconnect_max_ms: cfg.market_data.ws_reconnect_max_ms,
                                stale_after_ms: cfg.market_data.stale_after_ms,
                                ping_interval_ms: cfg.market_data.ping_interval_ms,
                            },
                            Arc::clone(&feed_bus),
                            Box::new(okx::OkxDecoder::new(feed_bus, sym)),
                        )
                        .await
                        {
                            tracing::error!(err = %e, "okx feed failed");
                        }
                    }));
                }
                Exchange::Binance => {
                    let sym = symbol.clone();
                    let feed_bus = Arc::clone(&bus);
                    handles.push(tokio::spawn(async move {
                        if let Err(e) = run_ws(
                            WsConfig {
                                url: binance::stream_url(&sym),
                                reconnect_base_ms: cfg.market_data.ws_reconnect_base_ms,
                                reconnect_max_ms: cfg.market_data.ws_reconnect_max_ms,
                                stale_after_ms: cfg.market_data.stale_after_ms,
                                ping_interval_ms: cfg.market_data.ping_interval_ms,
                            },
                            Arc::clone(&feed_bus),
                            Box::new(binance::BinanceDecoder::new(feed_bus, sym)),
                        )
                        .await
                        {
                            tracing::error!(err = %e, "binance feed failed");
                        }
                    }));
                }
                Exchange::Bybit => {
                    let sym = symbol.clone();
                    let feed_bus = Arc::clone(&bus);
                    handles.push(tokio::spawn(async move {
                        if let Err(e) = run_ws(
                            WsConfig {
                                url: bybit::BYBIT_PUBLIC_WS.to_string(),
                                reconnect_base_ms: cfg.market_data.ws_reconnect_base_ms,
                                reconnect_max_ms: cfg.market_data.ws_reconnect_max_ms,
                                stale_after_ms: cfg.market_data.stale_after_ms,
                                ping_interval_ms: cfg.market_data.ping_interval_ms,
                            },
                            Arc::clone(&feed_bus),
                            Box::new(bybit::BybitDecoder::new(feed_bus, sym)),
                        )
                        .await
                        {
                            tracing::error!(err = %e, "bybit feed failed");
                        }
                    }));
                }
                _ => {
                    tracing::warn!(?venue, "venue not supported for live feed, skipping");
                }
            }
        }
    }

    // Optional durability layer.
    let mut daily_budget_store = None;
    if cfg.persistence.enabled {
        match PostgresStore::connect(&cfg.persistence.postgres_url).await {
            Ok(store) => {
                if let Err(error) = store.migrate().await {
                    if live_solana_enabled {
                        return Err(error.into());
                    }
                    tracing::warn!(err = %error, "persistence migration failed");
                } else if live_solana_enabled {
                    daily_budget_store = Some(store.clone());
                }
                let _sink = PersistenceSink::spawn(Arc::clone(&bus), Arc::new(store));
                tracing::info!("postgres persistence enabled");
            }
            Err(error) if live_solana_enabled => return Err(error.into()),
            Err(error) => {
                tracing::warn!(err = %error, "postgres unavailable; persistence disabled")
            }
        }

        match RedisHotStateSink::spawn(Arc::clone(&bus), &cfg.persistence.redis_url).await {
            Ok(sink) => {
                let _sink = sink;
                tracing::info!("redis hot state enabled");
            }
            Err(e) => tracing::warn!(err = %e, "redis unavailable; hot state disabled"),
        }
    }
    if live_solana_enabled && daily_budget_store.is_none() {
        anyhow::bail!("Solana live execution requires a migrated PostgreSQL risk-budget store");
    }
    if let Some(store) = daily_budget_store.as_ref() {
        if store.has_unresolved_solana_execution_attempts().await? {
            anyhow::bail!(
                "unresolved Solana execution attempt exists in PostgreSQL; reconcile it before starting live execution"
            );
        }
    }

    let rebalance_interval = solana_rebalancer
        .as_ref()
        .map(|rebalancer| rebalancer.config().interval)
        .unwrap_or(Duration::from_secs(3_600));
    let mut rebalance_tick = tokio::time::interval(rebalance_interval);
    rebalance_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    tracing::info!(symbols = ?cfg.symbols, venues = ?cfg.venues, "trading engine started");

    loop {
        tokio::select! {
            Some(event) = market_sub.recv() => {
                metrics.record_market_event(&event);
                on_market_event(
                    &event,
                    &books,
                    &analytics,
                    &state,
                    &venues,
                    &mut strategies,
                    &risk,
                    &metrics,
                    running,
                    &mut wal_writer,
                ).await;
            }
            Some(event) = exec_sub.recv() => {
                wal_append_exec(&mut wal_writer, &event, &state);
                metrics.record_execution(&event);
                state.apply_execution_event(&event);
                PositionManager::on_execution_event(&state, &event);
                strategies.on_execution_event(&event);
            }
            Some(event) = ctrl_sub.recv() => {
                match event {
                    ControlEvent::Start => {
                        let unresolved_attempt = match daily_budget_store.as_ref() {
                            Some(store) => match store.has_unresolved_solana_execution_attempts().await {
                                Ok(unresolved) => unresolved,
                                Err(error) => {
                                    tracing::error!(%error, "could not verify unresolved Solana attempts");
                                    true
                                }
                            },
                            None => false,
                        };
                        if risk.is_halted() || unresolved_attempt {
                            tracing::warn!(
                                kill_switch_engaged = risk.is_halted(),
                                unresolved_solana_attempt = unresolved_attempt,
                                "start ignored while execution is halted or unreconciled"
                            );
                        } else {
                            strategies.start_all();
                            state.set_strategy_running(true);
                            running = true;
                            tracing::info!("strategies started");
                        }
                    }
                    ControlEvent::Stop => {
                        strategies.stop_all();
                        state.set_strategy_running(false);
                        running = false;
                        for ven in venues.iter() {
                            let _ = ven.cancel_all(None).await;
                        }
                        tracing::info!("strategies stopped");
                    }
                    ControlEvent::Reset => {
                        risk.set_kill_switch(false, "reset");
                        sync_risk_state(&state, &risk);
                        tracing::info!("kill switch released");
                    }
                    ControlEvent::KillSwitch { reason } => {
                        risk.set_kill_switch(true, reason);
                        sync_risk_state(&state, &risk);
                        strategies.stop_all();
                        state.set_strategy_running(false);
                        running = false;
                        for ven in venues.iter() {
                            if let Err(error) = ven.cancel_all(None).await {
                                tracing::error!(%error, venue = %ven.venue(), "cancel all failed during kill switch");
                            }
                        }
                        tracing::error!("kill switch engaged");
                    }
                }
            }
            Some(command) = solana_swap_rx.recv(), if manual_swap_config.is_some() => {
                let Some(executor) = solana_executor.as_ref().map(Arc::clone) else {
                    let _ = command.reply.send(Err(SolanaSwapError::NotConfigured));
                    continue;
                };
                let Some(config) = manual_swap_config.as_ref() else {
                    let _ = command.reply.send(Err(SolanaSwapError::NotConfigured));
                    continue;
                };
                let context = ManualSolanaSwapContext {
                    executor,
                    config: config.clone(),
                    store: daily_budget_store.clone(),
                    state: state.clone(),
                    risk: Arc::clone(&risk),
                    bus: Arc::clone(&bus),
                    execution_lock: Arc::clone(&live_execution_lock),
                };
                tokio::spawn(async move {
                    let SolanaSwapCommand {
                        action,
                        side,
                        amount,
                        minimum_output_amount,
                        reply,
                    } = command;
                    let result = handle_manual_solana_swap(
                        action,
                        side,
                        &amount,
                        minimum_output_amount.as_deref(),
                        context,
                    )
                    .await;
                    if reply.send(result).is_err() {
                        tracing::debug!("manual Solana swap response receiver closed");
                    }
                });
            }
            _ = rebalance_tick.tick(), if running && !risk.is_halted() && solana_rebalancer.is_some() => {
                let _execution_guard = live_execution_lock.lock().await;
                let rebalancer = solana_rebalancer.as_ref().expect("select guard checks rebalancer");
                let store = daily_budget_store.as_ref().expect("live mode requires persistence");
                let max_daily = rebalancer.config().max_daily_trade_usdc_micro;
                let mut halt_reason = None;
                let attempt = async {
                    let remaining = store.solana_daily_budget_remaining(max_daily).await?;
                    let Some(plan) = rebalancer.plan(remaining).await? else {
                        return Ok(());
                    };
                    let reserved = store
                        .reserve_solana_daily_budget(
                            plan.order_id,
                            plan.notional_usdc_micro,
                            max_daily,
                        )
                        .await?;
                    if !reserved {
                        return Ok(());
                    }
                    let submit_store = store.clone();
                    let execution = rebalancer
                        .execute_plan_with_submit_hook(&plan, &bus, move |order_id, signature| {
                            let store = submit_store.clone();
                            let signature = signature.to_owned();
                            async move {
                                store
                                    .record_solana_execution_signature(order_id, &signature)
                                    .await
                                    .map_err(|error| error.to_string())
                            }
                        })
                        .await;
                    match execution {
                        Ok(()) => {
                            if let Err(error) = store
                                .mark_solana_execution_attempt(
                                    plan.order_id,
                                    SolanaAttemptOutcome::Succeeded,
                                    None,
                                )
                                .await
                            {
                                halt_reason = Some(
                                    "Solana execution state could not be persisted; reconciliation required",
                                );
                                return Err(anyhow::Error::new(error));
                            }
                        }
                        Err(error) => {
                            let (outcome, signature) = match &error {
                                SolanaExecError::OutcomeUnknown { signature, .. } => {
                                    halt_reason = Some(
                                        "Solana swap outcome unknown; manual reconciliation required",
                                    );
                                    (SolanaAttemptOutcome::Unknown, Some(signature.as_str()))
                                }
                                _ => (SolanaAttemptOutcome::Rejected, None),
                            };
                            if let Err(persist_error) = store
                                .mark_solana_execution_attempt(plan.order_id, outcome, signature)
                                .await
                            {
                                tracing::error!(
                                    %persist_error,
                                    order_id = %plan.order_id,
                                    "could not persist Solana execution outcome"
                                );
                                halt_reason = Some(
                                    "Solana execution state could not be persisted; reconciliation required",
                                );
                            }
                            return Err(anyhow::Error::new(error));
                        }
                    }
                    Ok::<(), anyhow::Error>(())
                }
                .await;
                if let Some(reason) = halt_reason {
                    risk.set_kill_switch(true, reason);
                    sync_risk_state(&state, &risk);
                    strategies.stop_all();
                    state.set_strategy_running(false);
                    running = false;
                    tracing::error!(reason, "Solana live rebalancer halted");
                }
                if let Err(error) = attempt {
                    tracing::error!(%error, "Solana inventory rebalance failed");
                }
            }
        }
    }
}

struct ManualSolanaSwapContext {
    executor: Arc<SolanaLiveExecutor>,
    config: ManualSwapConfig,
    store: Option<PostgresStore>,
    state: EngineState,
    risk: Arc<RiskEngine>,
    bus: Arc<EventBus>,
    execution_lock: Arc<tokio::sync::Mutex<()>>,
}

async fn handle_manual_solana_swap(
    action: SolanaSwapAction,
    side: SolanaSwapSide,
    amount: &str,
    expected_minimum_output: Option<&str>,
    context: ManualSolanaSwapContext,
) -> Result<SolanaSwapReply, SolanaSwapError> {
    let ManualSolanaSwapContext {
        executor,
        config,
        store,
        state,
        risk,
        bus,
        execution_lock,
    } = context;
    let config = &config;
    let store = store.as_ref();
    let _execution_guard = if matches!(action, SolanaSwapAction::Execute) {
        Some(execution_lock.lock().await)
    } else {
        None
    };

    if matches!(action, SolanaSwapAction::Execute) {
        if !state.is_strategy_running() {
            return Err(SolanaSwapError::EngineNotRunning);
        }
        if risk.is_halted() {
            return Err(SolanaSwapError::KillSwitchEngaged);
        }
        let store = store.ok_or(SolanaSwapError::NotConfigured)?;
        if store
            .has_unresolved_solana_execution_attempts()
            .await
            .map_err(|error| {
                tracing::error!(%error, "could not check unresolved manual Solana attempts");
                SolanaSwapError::ExecutionFailed
            })?
        {
            return Err(SolanaSwapError::ReconciliationRequired);
        }
    }

    let (input_mint, output_mint, input_token, output_token, input_decimals, output_decimals) =
        match side {
            SolanaSwapSide::Buy => (USDC_MINT, WSOL_MINT, "USDC", "SOL", 6, 9),
            SolanaSwapSide::Sell => (WSOL_MINT, USDC_MINT, "SOL", "USDC", 9, 6),
        };
    let input_amount = parse_token_units(amount, input_decimals)?;
    let output_amount = executor
        .quote_output(input_mint, output_mint, input_amount)
        .await
        .map_err(|error| {
            tracing::warn!(%error, "manual Jupiter quote failed");
            SolanaSwapError::ExecutionFailed
        })?;
    let notional_usdc_micro = match side {
        SolanaSwapSide::Buy => input_amount,
        SolanaSwapSide::Sell => output_amount,
    };
    if notional_usdc_micro == 0 {
        return Err(SolanaSwapError::InvalidAmount);
    }
    if notional_usdc_micro > config.max_trade_usdc_micro {
        return Err(SolanaSwapError::TradeLimitExceeded);
    }
    let slippage_bps = config.slippage_bps;
    let minimum_output = minimum_output_amount(output_amount, slippage_bps);
    if minimum_output == 0 {
        return Err(SolanaSwapError::InvalidAmount);
    }

    if matches!(action, SolanaSwapAction::Quote) {
        return Ok(SolanaSwapReply::Quote(SolanaSwapQuote {
            side,
            input_token,
            output_token,
            input_amount: format_token_units(input_amount, input_decimals),
            output_amount: format_token_units(output_amount, output_decimals),
            minimum_output_amount: format_token_units(minimum_output, output_decimals),
            minimum_output_base_units: minimum_output.to_string(),
            slippage_bps,
            quoted_at_ms: TimestampMs::now().as_u64(),
        }));
    }

    if !state.is_strategy_running() {
        return Err(SolanaSwapError::EngineNotRunning);
    }
    if risk.is_halted() {
        return Err(SolanaSwapError::KillSwitchEngaged);
    }
    let expected_minimum_output = expected_minimum_output
        .ok_or(SolanaSwapError::InvalidAmount)?
        .parse::<u64>()
        .ok()
        .filter(|value| *value > 0)
        .ok_or(SolanaSwapError::InvalidAmount)?;
    if output_amount < expected_minimum_output {
        return Err(SolanaSwapError::QuoteExpired);
    }

    let wallet_balance = match side {
        SolanaSwapSide::Buy => executor.token_balance(USDC_MINT).await,
        SolanaSwapSide::Sell => executor.sol_balance_lamports().await,
    }
    .map_err(|error| {
        tracing::warn!(%error, "could not validate manual Jupiter swap balance");
        SolanaSwapError::ExecutionFailed
    })?;
    let spendable_balance = if side == SolanaSwapSide::Sell {
        wallet_balance.saturating_sub(config.min_sol_reserve_lamports)
    } else {
        wallet_balance
    };
    if input_amount > spendable_balance {
        return Err(SolanaSwapError::InsufficientBalance);
    }

    let store = store.ok_or(SolanaSwapError::NotConfigured)?;
    let remaining_budget = store
        .solana_daily_budget_remaining(config.max_daily_trade_usdc_micro)
        .await
        .map_err(|error| {
            tracing::error!(%error, "could not read manual Solana daily risk budget");
            SolanaSwapError::ExecutionFailed
        })?;
    if notional_usdc_micro > remaining_budget {
        return Err(SolanaSwapError::DailyBudgetExceeded);
    }

    let order_id = uuid::Uuid::new_v4();
    let reserved = match store
        .reserve_solana_daily_budget(
            order_id,
            notional_usdc_micro,
            config.max_daily_trade_usdc_micro,
        )
        .await
    {
        Ok(reserved) => reserved,
        Err(error) => {
            tracing::error!(%error, "could not reserve manual Solana daily risk budget");
            halt_for_solana_reconciliation(
                &state,
                &risk,
                &bus,
                "Solana budget reservation state is uncertain",
            )
            .await;
            return Err(SolanaSwapError::ReconciliationRequired);
        }
    };
    if !reserved {
        return Err(SolanaSwapError::DailyBudgetExceeded);
    }

    let intent_minimum_output = minimum_output.max(expected_minimum_output);
    let mut intent = OrderIntent::new(
        SolanaMarketId::new(SolanaProgram::JupiterV6, "jupiter-swap-v2"),
        match side {
            SolanaSwapSide::Buy => Side::Bid,
            SolanaSwapSide::Sell => Side::Ask,
        },
        input_mint,
        output_mint,
        input_amount,
        intent_minimum_output,
    )
    .with_slippage_bps(u32::from(slippage_bps))
    .with_ttl_secs(30);
    intent.id = order_id;
    intent.symbol = Symbol("SOL-USDC".into());
    intent.strategy_name = "manual_jupiter_swap".into();
    intent.created_at_ms = TimestampMs::now().as_u64();

    let signed_signature = Arc::new(std::sync::Mutex::new(None::<String>));
    let signature_for_hook = Arc::clone(&signed_signature);
    let state_for_hook = state.clone();
    let risk_for_hook = Arc::clone(&risk);
    let store_for_hook = store.clone();
    let execution = executor
        .execute_with_submit_hook(&intent, &bus, move |order_id, signature| {
            let signature = signature.to_owned();
            async move {
                if !state_for_hook.is_strategy_running() || risk_for_hook.is_halted() {
                    return Err("engine stopped or kill switch engaged before submission".into());
                }
                store_for_hook
                    .record_solana_execution_signature(order_id, &signature)
                    .await
                    .map_err(|error| error.to_string())?;
                *signature_for_hook
                    .lock()
                    .map_err(|_| "manual swap signature lock poisoned".to_owned())? =
                    Some(signature);
                Ok(())
            }
        })
        .await;

    match execution {
        Ok(result) => {
            if let Err(error) = store
                .mark_solana_execution_attempt(
                    order_id,
                    SolanaAttemptOutcome::Succeeded,
                    Some(&result.signature),
                )
                .await
            {
                tracing::error!(%error, order_id = %order_id, "could not persist successful manual Solana swap");
                halt_for_solana_reconciliation(
                    &state,
                    &risk,
                    &bus,
                    "successful Solana swap could not be persisted",
                )
                .await;
                return Err(SolanaSwapError::UnknownOutcome(result.signature));
            }
            Ok(SolanaSwapReply::Executed(SolanaSwapReceipt {
                signature: result.signature,
                confirmed: result.confirmed,
                input_amount: format_token_units(result.total_input_amount, input_decimals),
                output_amount: format_token_units(result.total_output_amount, output_decimals),
                network_fee_lamports: result.network_fee_lamports.to_string(),
            }))
        }
        Err(error) => {
            let unknown_signature = match &error {
                SolanaExecError::OutcomeUnknown { signature, .. } => Some(signature.clone()),
                _ => None,
            };
            let outcome = if unknown_signature.is_some() {
                SolanaAttemptOutcome::Unknown
            } else {
                SolanaAttemptOutcome::Rejected
            };
            let stored_signature = match signed_signature.lock() {
                Ok(signature) => signature.clone(),
                Err(_) => {
                    tracing::error!(order_id = %order_id, "manual swap signature lock poisoned");
                    None
                }
            };
            let signature = unknown_signature.clone().or(stored_signature);
            if let Err(persist_error) = store
                .mark_solana_execution_attempt(order_id, outcome, signature.as_deref())
                .await
            {
                tracing::error!(%persist_error, order_id = %order_id, "could not persist failed manual Solana swap");
                halt_for_solana_reconciliation(
                    &state,
                    &risk,
                    &bus,
                    "manual Solana execution state could not be persisted",
                )
                .await;
                return Err(signature
                    .map(SolanaSwapError::UnknownOutcome)
                    .unwrap_or(SolanaSwapError::ReconciliationRequired));
            }
            if let Some(signature) = unknown_signature {
                halt_for_solana_reconciliation(
                    &state,
                    &risk,
                    &bus,
                    "manual Solana swap outcome is unknown",
                )
                .await;
                return Err(SolanaSwapError::UnknownOutcome(signature));
            }
            tracing::warn!(%error, order_id = %order_id, "manual Jupiter swap rejected");
            Err(SolanaSwapError::ExecutionFailed)
        }
    }
}

fn parse_token_units(amount: &str, decimals: u32) -> Result<u64, SolanaSwapError> {
    let amount = amount.trim();
    let mut parts = amount.split('.');
    let whole = parts.next().ok_or(SolanaSwapError::InvalidAmount)?;
    let fraction = parts.next().unwrap_or("");
    if parts.next().is_some()
        || whole.is_empty()
        || !whole.bytes().all(|byte| byte.is_ascii_digit())
        || !fraction.bytes().all(|byte| byte.is_ascii_digit())
        || fraction.len() > decimals as usize
    {
        return Err(SolanaSwapError::InvalidAmount);
    }
    let scale = 10u64.pow(decimals);
    let whole = whole
        .parse::<u64>()
        .map_err(|_| SolanaSwapError::InvalidAmount)?;
    let fractional = if fraction.is_empty() {
        0
    } else {
        let padded = format!("{fraction:0<width$}", width = decimals as usize);
        padded
            .parse::<u64>()
            .map_err(|_| SolanaSwapError::InvalidAmount)?
    };
    let units = whole
        .checked_mul(scale)
        .and_then(|whole| whole.checked_add(fractional))
        .filter(|units| *units > 0)
        .ok_or(SolanaSwapError::InvalidAmount)?;
    Ok(units)
}

fn format_token_units(amount: u64, decimals: u32) -> String {
    let scale = 10u64.pow(decimals);
    let whole = amount / scale;
    let fractional = amount % scale;
    if fractional == 0 {
        return whole.to_string();
    }
    let fractional = format!("{fractional:0width$}", width = decimals as usize);
    format!("{whole}.{}", fractional.trim_end_matches('0'))
}

fn minimum_output_amount(quoted_output: u64, slippage_bps: u16) -> u64 {
    (u128::from(quoted_output) * u128::from(10_000u16.saturating_sub(slippage_bps)) / 10_000) as u64
}

async fn halt_for_solana_reconciliation(
    state: &EngineState,
    risk: &RiskEngine,
    bus: &EventBus,
    reason: &'static str,
) {
    risk.set_kill_switch(true, reason);
    state.set_strategy_running(false);
    sync_risk_state(state, risk);
    let result = bus
        .control()
        .publish_blocking(ControlEvent::KillSwitch {
            reason: reason.into(),
        })
        .await;
    if !result.is_ok() {
        tracing::error!(
            ?result,
            "could not publish Solana reconciliation kill switch"
        );
    }
}

fn cfg_symbol_seed(symbol: &Symbol) -> u64 {
    symbol
        .as_str()
        .bytes()
        .fold(0x5EED, |acc, b| acc.wrapping_mul(31).wrapping_add(b as u64))
}

fn record_stage(metrics: &Metrics, stage: LatencyStage, started: Instant, event_ts: TimestampMs) {
    metrics.record_latency(&LatencyMeasurement {
        stage,
        nanos: started.elapsed().as_nanos() as u64,
        event_ts,
    });
}

fn sync_risk_state(state: &EngineState, risk: &RiskEngine) {
    let mut status = state.risk_snapshot();
    status.halted = risk.is_halted();
    status.halt_reason = risk.halt_reason();
    status.updated_at = lq_types::TimestampMs::now();
    *state.risk.write() = status;
}

#[allow(clippy::too_many_arguments)]
async fn on_market_event(
    event: &MarketEvent,
    books: &BookStore,
    analytics: &DashMap<(Exchange, Symbol), MarketStateEngine>,
    state: &EngineState,
    venues: &DashMap<Exchange, Arc<PaperExecutionVenue>>,
    strategies: &mut StrategyEngine,
    risk: &RiskEngine,
    metrics: &Metrics,
    running: bool,
    wal: &mut Option<WalWriter>,
) {
    let (venue, symbol) = match event {
        MarketEvent::Snapshot(s) => (s.venue, s.symbol.clone()),
        MarketEvent::Delta(d) => (d.venue, d.symbol.clone()),
        MarketEvent::Trade(t) => (t.venue, t.symbol.clone()),
        MarketEvent::Tick(t) => (t.venue, t.symbol.clone()),
        MarketEvent::Status {
            venue,
            symbol,
            status,
            ..
        } => {
            match status {
                FeedStatus::Disconnected => {
                    tracing::warn!(venue = %venue, symbol = %symbol, "feed disconnected; orders suspect");
                    risk.on_venue_reconnecting(*venue);
                    sync_risk_state(state, risk);
                }
                FeedStatus::Healthy | FeedStatus::Resync => {
                    risk.on_venue_connected(*venue);
                    sync_risk_state(state, risk);
                }
                FeedStatus::Stale => {
                    tracing::warn!(venue = %venue, symbol = %symbol, "feed stale");
                }
            }
            return;
        }
    };

    let loop_start = Instant::now();
    let event_ts = event.event_ts();

    let outcome = books.ingest(event);
    if matches!(outcome, lq_orderbook::engine::IngestOutcome::Gap { .. }) {
        tracing::warn!(venue = %venue, symbol = %symbol, ?outcome, "sequence gap; awaiting resync");
    }
    record_stage(metrics, LatencyStage::BookIngest, loop_start, event_ts);

    if let MarketEvent::Trade(trade) = event {
        if let Some(mut engine) = analytics.get_mut(&(venue, symbol.clone())) {
            engine.record_trade(trade.clone());
        }
    }

    let key = (venue, symbol.clone());
    let Some(book) = books.book(venue, &symbol) else {
        return;
    };
    let Some(engine) = analytics.get(&key) else {
        return;
    };
    let ms = engine.compute(&book, event.event_ts());
    record_stage(metrics, LatencyStage::BookAnalytics, loop_start, event_ts);
    state.market_state.insert(key.clone(), ms.clone());

    // Run the strategy on the fresh state and act on its decisions.
    if running && !state.is_halted() {
        let inventory_ref = state.inventory.get(&symbol);
        let inventory = inventory_ref.as_deref();
        let position = state
            .positions
            .get(&(venue, symbol.clone()))
            .map(|p| p.clone());
        let position_ref = position.as_ref();
        let decisions =
            strategies.on_market_state(&ms, inventory, position_ref, state.is_halted(), true);
        record_stage(
            metrics,
            LatencyStage::StrategyDecision,
            loop_start,
            event_ts,
        );
        for decision in decisions {
            apply_decision(&decision, venues, risk, state, ms.event_ts, metrics, wal).await;
        }
    }

    // Match resting orders against the (possibly moved) book.
    sweep_working_orders(venues, books).await;

    // Keep the observable risk status (kill switch / halt reason) in sync with
    // the risk engine, which may trip itself (e.g. daily-loss limit).
    sync_risk_state(state, risk);

    metrics.observe_state(state);
    record_stage(metrics, LatencyStage::EndToEnd, loop_start, event_ts);
}

async fn apply_decision(
    decision: &StrategyDecision,
    venues: &DashMap<Exchange, Arc<PaperExecutionVenue>>,
    risk: &RiskEngine,
    state: &EngineState,
    now: TimestampMs,
    metrics: &Metrics,
    wal: &mut Option<WalWriter>,
) {
    match decision {
        StrategyDecision::Quote(intent) => {
            let Some(ven) = venues.get(&intent.venue).map(|v| v.clone()) else {
                return;
            };
            let _ = ven.cancel_all(Some(&intent.symbol)).await;
            for (side, leg) in [
                (lq_types::Side::Bid, intent.bid),
                (lq_types::Side::Ask, intent.ask),
            ] {
                let Some(leg) = leg else {
                    continue;
                };
                place_checked(
                    &ven,
                    side,
                    &intent.symbol,
                    OrderType::Limit,
                    leg.price,
                    leg.qty,
                    risk,
                    state,
                    now,
                    metrics,
                    wal,
                )
                .await;
            }
        }
        StrategyDecision::MarketOrder(signal) => {
            let Some(ven) = venues.get(&signal.venue).map(|v| v.clone()) else {
                return;
            };
            place_checked(
                &ven,
                signal.side,
                &signal.symbol,
                OrderType::Market,
                signal.price,
                signal.qty,
                risk,
                state,
                now,
                metrics,
                wal,
            )
            .await;
        }
        StrategyDecision::StandDown { .. } => {
            for ven in venues.iter() {
                let _ = ven.cancel_all(None).await;
            }
        }
        StrategyDecision::Hold => {}
    }
}

#[allow(clippy::too_many_arguments)]
async fn place_checked(
    ven: &PaperExecutionVenue,
    side: lq_types::Side,
    symbol: &Symbol,
    order_type: OrderType,
    price: lq_types::Price,
    qty: lq_types::Qty,
    risk: &RiskEngine,
    state: &EngineState,
    now: TimestampMs,
    metrics: &Metrics,
    wal: &mut Option<WalWriter>,
) {
    let Some(market) = state
        .market_state
        .get(&(ven.venue(), symbol.clone()))
        .map(|m| m.clone())
    else {
        tracing::warn!(
            venue = %ven.venue(),
            symbol = %symbol,
            "no market state; refusing to submit order"
        );
        return;
    };

    let order = Order::new(
        ven.venue(),
        symbol.clone(),
        side,
        order_type,
        Some(price),
        qty,
    );
    let risk_start = Instant::now();
    match risk.approve_order_at(order, &market, now) {
        Ok(approved) => {
            place(ven, &approved, state, metrics, now, wal).await;
        }
        Err(RiskDecision::Reject(reason)) | Err(RiskDecision::Halt(reason)) => {
            tracing::debug!(code = ?reason.code, detail = %reason.detail, "risk reject");
        }
        Err(RiskDecision::Reduce { reason, .. }) => {
            // The gate reduces internally; this arm is unreachable but keeps
            // the match exhaustive.
            tracing::debug!(code = ?reason.code, "risk reduce without capability");
        }
        Err(RiskDecision::Allow) => {}
    }
    record_stage(metrics, LatencyStage::RiskValidation, risk_start, now);
}

async fn place(
    ven: &PaperExecutionVenue,
    approved: &ApprovedOrder,
    state: &EngineState,
    metrics: &Metrics,
    now: TimestampMs,
    wal: &mut Option<WalWriter>,
) {
    let submit_start = Instant::now();
    let approved_order = approved.order();
    let mut projected = approved_order.clone();
    if OrderStateMachine::transition(projected.status, OrderStatus::Submitted).is_ok() {
        projected.status = OrderStatus::Submitted;
    }
    state.orders.insert(projected.order_id, projected);

    match ven.place_order(approved).await {
        Ok(placement) => {
            if placement.status == OrderStatus::Rejected {
                state.set_order_status(approved_order.order_id, OrderStatus::Rejected);
                tracing::warn!(order = %approved_order.order_id, "venue rejected order");
            } else {
                // Accepted: sequence it. Rejected placements never enter the
                // log (the venue refused them outright).
                wal_append(
                    wal,
                    MarketId::new(approved_order.venue, approved_order.symbol.clone()),
                    now.as_u64(),
                    EntryPayload::PlaceOrder(PlaceOrderCmd {
                        order_id: approved_order.order_id,
                        client_order_id: approved_order.client_order_id.clone(),
                        side: approved_order.side,
                        order_type: approved_order.order_type,
                        price: approved_order.price,
                        quantity: approved_order.quantity,
                        time_in_force: approved_order.time_in_force,
                        ..Default::default()
                    }),
                );
            }
        }
        Err(VenueError::Rejected(reason)) => {
            state.set_order_status(approved_order.order_id, OrderStatus::Rejected);
            tracing::warn!(
                order = %approved_order.order_id,
                %reason,
                "venue rejected order"
            );
        }
        Err(VenueError::Timeout) => {
            // The venue may still have accepted the order. Do not retry until
            // reconciliation by client_order_id confirms the outcome.
            state.set_order_status(approved_order.order_id, OrderStatus::Unknown);
            tracing::warn!(
                order = %approved_order.order_id,
                client_order_id = %approved_order.client_order_id,
                "submit timed out; order marked unknown for reconciliation"
            );
        }
        Err(e) => {
            state.set_order_status(approved_order.order_id, OrderStatus::Failed);
            tracing::warn!(order = %approved_order.order_id, err = %e, "order placement failed");
        }
    }
    record_stage(metrics, LatencyStage::ExecutionSubmit, submit_start, now);
}

/// Fill resting orders whose limit price is now crossed by the book.
async fn sweep_working_orders(
    venues: &DashMap<Exchange, Arc<PaperExecutionVenue>>,
    books: &BookStore,
) {
    for ven in venues.iter() {
        for id in ven.working_order_ids() {
            let Some(order) = ven.order_snapshot(id) else {
                continue;
            };
            if order.status.is_terminal() {
                continue;
            }
            let Some(limit) = order.price else {
                continue;
            };
            let Some(book) = books.book(order.venue, &order.symbol) else {
                continue;
            };
            let Some(best_bid) = book.best_bid() else {
                continue;
            };
            let Some(best_ask) = book.best_ask() else {
                continue;
            };
            let crossed = match order.side {
                lq_types::Side::Bid => best_ask <= limit,
                lq_types::Side::Ask => best_bid >= limit,
            };
            if !crossed {
                continue;
            }
            let remaining = (order.quantity - order.filled_quantity).max(lq_types::Qty::ZERO);
            if remaining <= lq_types::Qty::ZERO {
                continue;
            }
            if let Ok(fill) = ven.report_fill(id, limit, remaining, false).await {
                tracing::info!(
                    venue = %order.venue,
                    symbol = %order.symbol,
                    side = ?order.side,
                    price = %limit,
                    qty = %remaining,
                    fee = %fill.fee,
                    "maker fill"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manual_swap_amounts_are_exact_and_precision_bounded() {
        assert_eq!(parse_token_units("10.000001", 6).unwrap(), 10_000_001);
        assert_eq!(parse_token_units("0.000000001", 9).unwrap(), 1);
        assert_eq!(format_token_units(10_000_001, 6), "10.000001");
        assert_eq!(format_token_units(1_000_000_000, 9), "1");
        assert!(parse_token_units("0", 6).is_err());
        assert!(parse_token_units("1.0000001", 6).is_err());
        assert!(parse_token_units("1e2", 6).is_err());
        assert!(parse_token_units("18446744073709551616", 6).is_err());
    }

    #[test]
    fn manual_swap_minimum_output_applies_configured_slippage() {
        assert_eq!(minimum_output_amount(1_000_000, 50), 995_000);
    }
}
