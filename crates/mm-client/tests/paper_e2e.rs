//! End-to-end paper trading through the authenticated Gateway over real HTTP.
//!
//! No venue adapter is involved: the Gateway's deterministic sequencer is the
//! terminal write path. The tests exercise signed ingress, lifecycle
//! cancel/replace, fills, duplicate nonces, stale timestamps, schema rejection,
//! rate-limit retry and reconnect.

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use lq_core::config::MarketMakingConfig;
use lq_core::models::{Inventory, MarketRegime, MarketState};
use lq_gateway::{GatewayConfig, GatewayServer, OrderGateway, RateLimitConfig};
use lq_mm_client::{
    ClientConfig, ClientSigner, Clock, FixedClock, GatewayClient, MmRunner, QuotePlanner,
    SubmitOutcome,
};
use lq_perps::PerpsState;
use lq_sequencer::{EntryPayload, MarketId, PlaceOrderCmd, Sequencer, SequencerConfig, StpPolicy};
use lq_strategy::MarketMakingStrategy;
use lq_types::{Exchange, OrderType, Side, Symbol, TimeInForce};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

fn market() -> MarketId {
    MarketId::new(Exchange::Binance, "BTC-USDT".parse::<Symbol>().unwrap())
}

fn verifying_hex(signer: &ClientSigner) -> String {
    signer.public_key_hex()
}

struct Gateway {
    addr: SocketAddr,
    server: GatewayServer,
    _tmp: TempDir,
    handle: JoinHandle<()>,
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

async fn spawn_gateway(rate_limit: RateLimitConfig, bind: Option<SocketAddr>) -> Gateway {
    let tmp = TempDir::new().unwrap();
    let signer = ClientSigner::from_seed("mm-1", [21u8; 32]);
    let mut gateway = OrderGateway::new(GatewayConfig {
        rate_limit,
        ..GatewayConfig::default()
    });
    gateway
        .keys_mut()
        .register_hex("mm-1", &verifying_hex(&signer));
    assert!(gateway.keys().get("mm-1").is_some());

    let mut seq = Sequencer::open(SequencerConfig::new(tmp.path()), PerpsState::new()).unwrap();
    seq.append_with_outputs(
        market(),
        Some(1_000),
        EntryPayload::Transfer {
            subaccount: 1,
            amount: Decimal::from(1_000_000),
        },
    )
    .unwrap();
    seq.append_with_outputs(
        market(),
        Some(1_001),
        EntryPayload::Transfer {
            subaccount: 2,
            amount: Decimal::from(1_000_000),
        },
    )
    .unwrap();

    let server = GatewayServer::new(seq, gateway, None);
    let listener = match bind {
        Some(addr) => TcpListener::bind(addr).await.unwrap(),
        None => TcpListener::bind("127.0.0.1:0").await.unwrap(),
    };
    let addr = listener.local_addr().unwrap();
    let app: Router = server.clone().router();
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Gateway {
        addr,
        server,
        _tmp: tmp,
        handle,
    }
}

fn make_client(addr: SocketAddr, clock: Arc<dyn Clock>) -> GatewayClient {
    GatewayClient::new(
        ClientConfig {
            base_url: format!("http://{addr}"),
            path: "/v1/orders".into(),
            max_attempts: 3,
            retry_backoff_ms: 20,
            request_timeout_ms: 500,
        },
        ClientSigner::from_seed("mm-1", [21u8; 32]),
        clock,
    )
    .unwrap()
}

fn strategy() -> MarketMakingStrategy {
    MarketMakingStrategy::new(
        "BTC-USDT".parse().unwrap(),
        Exchange::Binance,
        MarketMakingConfig {
            half_spread_bps: 5.0,
            min_spread_bps: 2.0,
            max_spread_bps: 30.0,
            quote_qty: dec!(0.01),
            inventory_max_qty: dec!(0.5),
            quote_refresh_ms: 0,
            vol_scale_half_spread: false,
            ..MarketMakingConfig::default()
        },
    )
}

fn make_runner(addr: SocketAddr, clock: Arc<dyn Clock>) -> MmRunner {
    let planner = QuotePlanner::new(market(), "mm-1", 1, strategy(), 0xA3E1_5EED_0000_0001);
    MmRunner::new(planner, make_client(addr, clock))
}

fn market_state() -> MarketState {
    MarketState {
        venue: Exchange::Binance,
        symbol: "BTC-USDT".parse().unwrap(),
        event_ts: lq_types::TimestampMs(1_000),
        best_bid: dec!(99.9),
        best_ask: dec!(100.1),
        mid: dec!(100.0),
        spread: dec!(0.2),
        spread_bps: 20.0,
        orderbook_imbalance: 0.0,
        microprice: dec!(100.0),
        vwap: dec!(100.0),
        depth_bid: dec!(5.0),
        depth_ask: dec!(5.0),
        num_bid_levels: 10,
        num_ask_levels: 10,
        buy_volume: dec!(1.0),
        sell_volume: dec!(1.0),
        trade_intensity: 1.0,
        realized_volatility: 0.0001,
        price_impact_estimate: 0.0,
        regime: MarketRegime::Normal,
        stale: false,
    }
}

fn flat_inventory() -> Inventory {
    Inventory {
        symbol: "BTC-USDT".parse().unwrap(),
        net_qty: dec!(0.0),
        avg_entry: dec!(100.0),
        realized_pnl: dec!(0.0),
        event_ts: lq_types::TimestampMs(0),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn signed_quotes_are_committed_and_fill_in_paper_state() {
    let gateway = spawn_gateway(RateLimitConfig::default(), None).await;
    let clock = Arc::new(FixedClock::new(lq_gateway::server::wall_clock_ms()));
    let mut runner = make_runner(gateway.addr, clock);

    let report = runner
        .on_market_state(&market_state(), Some(&flat_inventory()))
        .await;
    assert_eq!(report.planned_orders, 2);
    assert_eq!(report.live_orders, 2);
    assert!(
        report.outcomes.iter().all(SubmitOutcome::is_accepted),
        "quote rejected: {:?}",
        report.outcomes
    );
    // Transfers occupied sequences 1 and 2; the two quote legs are 3 and 4.
    assert_eq!(gateway.server.last_global_seq(), 4);
    assert_eq!(
        gateway
            .server
            .inspect_state(|s| s.clob().open_order_count()),
        2
    );

    // A crossing sell through the same authenticated Gateway identity must fill
    // the resting bid and leave the ask resting. Reusing the runner's client
    // keeps the nonce sequence monotonic for `mm-1`.
    let crossing = PlaceOrderCmd {
        order_id: uuid::Uuid::from_u128(0xDEAD_BEEF),
        client_order_id: "cross-1".into(),
        side: Side::Ask,
        order_type: OrderType::Limit,
        price: Some(dec!(99.0)),
        quantity: dec!(0.01),
        time_in_force: TimeInForce::Gtc,
        owner: String::new(),
        stp: StpPolicy::None,
        expiration_ms: None,
        subaccount: Some(2),
        reduce_only: false,
    };
    let outcome = runner.client_mut().place(market(), crossing).await;
    assert!(outcome.is_accepted(), "crossing order: {outcome:?}");

    let (open, maker_pos, taker_pos) = gateway.server.inspect_state(|s| {
        (
            s.clob().open_order_count(),
            s.position(1, &market()),
            s.position(2, &market()),
        )
    });
    assert_eq!(open, 1, "one maker leg should remain");
    assert_ne!(maker_pos, Decimal::ZERO, "maker should hold inventory");
    assert_ne!(taker_pos, Decimal::ZERO, "taker should hold inventory");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn duplicate_nonce_is_idempotent_and_never_applied_twice() {
    let gateway = spawn_gateway(RateLimitConfig::default(), None).await;
    let client = make_client(
        gateway.addr,
        Arc::new(FixedClock::new(lq_gateway::server::wall_clock_ms())),
    );
    let ts = lq_gateway::server::wall_clock_ms();
    let order = PlaceOrderCmd {
        order_id: uuid::Uuid::from_u128(0x11),
        client_order_id: "dup-1".into(),
        side: Side::Bid,
        order_type: OrderType::Limit,
        price: Some(dec!(99.0)),
        quantity: dec!(0.01),
        time_in_force: TimeInForce::Gtc,
        owner: String::new(),
        stp: StpPolicy::None,
        expiration_ms: None,
        subaccount: Some(1),
        reduce_only: false,
    };
    let envelope =
        client
            .signer()
            .sign(market(), 1, ts, lq_gateway::GatewayCommand::Place { order });

    let first = client.submit_envelope(&envelope).await;
    assert!(first.is_accepted(), "{first:?}");
    let seq_after_first = gateway.server.last_global_seq();

    let second = client.submit_envelope(&envelope).await;
    assert_eq!(second, SubmitOutcome::Duplicate { attempts: 1 });
    assert_eq!(
        gateway.server.last_global_seq(),
        seq_after_first,
        "duplicate must not consume a sequence"
    );
    assert_eq!(
        gateway
            .server
            .inspect_state(|s| s.clob().open_order_count()),
        1
    );
}

struct ScriptedClock {
    times: Mutex<VecDeque<u64>>,
    fallback: u64,
}

impl Clock for ScriptedClock {
    fn now_ms(&self) -> u64 {
        self.times
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(self.fallback)
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stale_timestamp_is_rejected_then_resigned_and_accepted() {
    let gateway = spawn_gateway(RateLimitConfig::default(), None).await;
    let now = lq_gateway::server::wall_clock_ms();
    let client = make_client(gateway.addr, Arc::new(FixedClock::new(now)));

    // Low-level: an explicitly stale envelope is classified, not silently
    // retried.
    let stale_env = client.signer().sign(
        market(),
        1,
        now.saturating_sub(60_000),
        lq_gateway::GatewayCommand::Place { order: order(0x21) },
    );
    match client.submit_envelope(&stale_env).await {
        SubmitOutcome::Stale { code, .. } => assert_eq!(code, "timestamp_stale"),
        other => panic!("expected stale, got {other:?}"),
    }

    // High-level: first clock read is stale, second is fresh; the client
    // re-signs with a new nonce and succeeds without operator help.
    let scripted = Arc::new(ScriptedClock {
        times: Mutex::new(VecDeque::from([now.saturating_sub(60_000), now])),
        fallback: now,
    });
    let mut retrying = make_client(gateway.addr, scripted);
    match retrying.place(market(), order(0x22)).await {
        SubmitOutcome::Accepted { attempts, .. } => assert_eq!(attempts, 2),
        other => panic!("expected accepted after resign, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn invalid_schema_is_rejected_without_retry() {
    let gateway = spawn_gateway(RateLimitConfig::default(), None).await;
    let mut client = make_client(
        gateway.addr,
        Arc::new(FixedClock::new(lq_gateway::server::wall_clock_ms())),
    );
    let seq_before = gateway.server.last_global_seq();
    let mut bad = order(0x31);
    bad.quantity = Decimal::ZERO;

    match client.place(market(), bad).await {
        SubmitOutcome::Rejected {
            code,
            status,
            attempts,
        } => {
            assert_eq!(code, "invalid_quantity");
            assert_eq!(status, 400);
            assert_eq!(attempts, 1);
        }
        other => panic!("expected rejected, got {other:?}"),
    }
    assert_eq!(gateway.server.last_global_seq(), seq_before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn rate_limit_is_retried_with_backoff() {
    let gateway = spawn_gateway(
        RateLimitConfig {
            max_requests: 1,
            window_ms: 50,
        },
        None,
    )
    .await;
    let mut client = GatewayClient::new(
        ClientConfig {
            base_url: format!("http://{}", gateway.addr),
            path: "/v1/orders".into(),
            max_attempts: 4,
            retry_backoff_ms: 100,
            request_timeout_ms: 500,
        },
        ClientSigner::from_seed("mm-1", [21u8; 32]),
        Arc::new(FixedClock::new(lq_gateway::server::wall_clock_ms())),
    )
    .unwrap();

    assert!(client.place(market(), order(0x41)).await.is_accepted());
    match client.place(market(), order(0x42)).await {
        SubmitOutcome::Accepted { attempts, .. } => assert!(attempts >= 2, "{attempts}"),
        other => panic!("expected rate-limit retry to succeed, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reconnect_retries_until_gateway_returns() {
    let gateway = spawn_gateway(RateLimitConfig::default(), None).await;
    let addr = gateway.addr;

    // Take the Gateway down; the same endpoint now refuses connections.
    gateway.handle.abort();
    tokio::time::sleep(Duration::from_millis(150)).await;

    let mut client = GatewayClient::new(
        ClientConfig {
            base_url: format!("http://{addr}"),
            path: "/v1/orders".into(),
            max_attempts: 2,
            retry_backoff_ms: 10,
            request_timeout_ms: 150,
        },
        ClientSigner::from_seed("mm-1", [21u8; 32]),
        Arc::new(FixedClock::new(lq_gateway::server::wall_clock_ms())),
    )
    .unwrap();
    match client.place(market(), order(0x51)).await {
        SubmitOutcome::Retryable { .. } => {}
        other => panic!("expected retryable while down, got {other:?}"),
    }

    // Bring the same Gateway back on the same address. State is unchanged;
    // the next signed command is accepted.
    let listener = TcpListener::bind(addr).await.unwrap();
    let app: Router = gateway.server.clone().router();
    let _handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    match client.place(market(), order(0x52)).await {
        SubmitOutcome::Accepted { .. } => {}
        other => panic!("expected accepted after reconnect, got {other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn quote_refresh_cancels_previous_orders() {
    let gateway = spawn_gateway(RateLimitConfig::default(), None).await;
    let clock = Arc::new(FixedClock::new(lq_gateway::server::wall_clock_ms()));
    let mut runner = make_runner(gateway.addr, clock);

    let first = runner
        .on_market_state(&market_state(), Some(&flat_inventory()))
        .await;
    assert_eq!(first.live_orders, 2);
    let second = runner
        .on_market_state(&market_state(), Some(&flat_inventory()))
        .await;
    assert_eq!(
        second.live_orders, 2,
        "old quotes cancelled before replacement"
    );
    assert_eq!(runner.stats().cancelled, 2);
    assert_eq!(
        gateway
            .server
            .inspect_state(|s| s.clob().open_order_count()),
        2
    );
}

fn order(id: u128) -> PlaceOrderCmd {
    PlaceOrderCmd {
        order_id: uuid::Uuid::from_u128(id),
        client_order_id: format!("c-{id}"),
        side: Side::Bid,
        order_type: OrderType::Limit,
        price: Some(dec!(99.0)),
        quantity: dec!(0.01),
        time_in_force: TimeInForce::Gtc,
        owner: String::new(),
        stp: StpPolicy::None,
        expiration_ms: None,
        subaccount: Some(1),
        reduce_only: false,
    }
}
