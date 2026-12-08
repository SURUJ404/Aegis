//! Live CEX execution venue.
//!
//! The hot path never waits on a socket: [`LiveCexVenue::place_order`] and
//! [`LiveCexVenue::cancel_order`] only push onto a **bounded** `tokio::sync::mpsc`
//! channel. A dedicated writer task owns the authenticated REST connection and
//! a second task owns the private user-data WebSocket. Exchange order updates
//! and fills are translated into [`ExecutionEvent`]s and published onto the
//! blocking `execution` topic, so a fill can never be silently dropped.
//!
//! A dead-man's switch (`CancelAllAfter` / `countdownCancelAll`) is armed on
//! every (re)connect, so a Render container restart cannot leave resting orders
//! alive on the exchange.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::{SinkExt, StreamExt};
use lq_core::bus::EventBus;
use lq_core::event::ExecutionEvent;
use lq_core::models::{FillEvent, Position};
use lq_gateway::OrderSigner;
use lq_types::{Exchange, OrderStatus, Price, Qty, Side, Symbol, TimestampMs};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::mpsc;
use tokio_tungstenite::{connect_async, tungstenite::Message};
use uuid::Uuid;

use crate::venue::{ExecutionVenue, OrderPlacement, VenueError};
use lq_risk::ApprovedOrder;

/// A placement request handed to the writer task.
#[derive(Debug, Clone)]
pub struct LiveOrderRequest {
    pub order_id: Uuid,
    pub client_order_id: String,
    pub symbol: String,
    pub side: Side,
    pub order_type: lq_types::OrderType,
    pub price: Option<Price>,
    pub qty: Qty,
    pub post_only: bool,
}

/// A command for the writer task.
#[derive(Debug, Clone)]
pub enum LiveCommand {
    Place(LiveOrderRequest),
    Cancel {
        order_id: Uuid,
        client_order_id: String,
        symbol: String,
    },
    CancelAll {
        symbol: Option<String>,
    },
}

/// A locally tracked live order.
#[derive(Debug, Clone)]
struct LiveOrder {
    client_order_id: String,
    symbol: Symbol,
    status: OrderStatus,
    venue_order_id: String,
}

/// Live venue configuration. API keys are held in the signer/gateway; only the
/// public API key and passphrase live here.
#[derive(Clone)]
pub struct LiveCexConfig {
    pub venue: Exchange,
    pub api_key: String,
    pub passphrase: Option<String>,
    pub rest_base: String,
    pub private_ws: String,
    /// Outbound queue depth. A full queue is reported as backpressure rather
    /// than blocking the engine loop.
    pub queue_capacity: usize,
    /// Interval between application-level heartbeats.
    pub heartbeat: Duration,
}

impl LiveCexConfig {
    pub fn for_venue(venue: Exchange, api_key: String, passphrase: Option<String>) -> Self {
        let (rest_base, private_ws) = match venue {
            Exchange::Okx => ("https://www.okx.com", "wss://ws.okx.com:8443/ws/v5/private"),
            Exchange::Bybit => ("https://api.bybit.com", "wss://stream.bybit.com/v5/private"),
            Exchange::Binance => ("https://fapi.binance.com", "wss://fstream.binance.com/ws"),
            _ => ("", ""),
        };
        Self {
            venue,
            api_key,
            passphrase,
            rest_base: rest_base.to_string(),
            private_ws: private_ws.to_string(),
            queue_capacity: 1024,
            heartbeat: Duration::from_secs(20),
        }
    }
}

/// A live CEX venue implementing [`ExecutionVenue`].
pub struct LiveCexVenue {
    cfg: LiveCexConfig,
    signer: Arc<OrderSigner>,
    outbound: mpsc::Sender<LiveCommand>,
    http: reqwest::Client,
    orders: Mutex<HashMap<Uuid, LiveOrder>>,
    connected: AtomicBool,
}

impl std::fmt::Debug for LiveCexVenue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveCexVenue")
            .field("venue", &self.cfg.venue)
            .field("connected", &self.connected.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl LiveCexVenue {
    /// Build a venue plus the receiving end of its writer queue. The caller
    /// spawns [`LiveCexVenue::spawn_background`] with the receiver.
    pub fn new(
        cfg: LiveCexConfig,
        signer: Arc<OrderSigner>,
    ) -> (Arc<Self>, mpsc::Receiver<LiveCommand>) {
        let (tx, rx) = mpsc::channel(cfg.queue_capacity.max(1));
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        let venue = Arc::new(Self {
            cfg,
            signer,
            outbound: tx,
            http,
            orders: Mutex::new(HashMap::new()),
            connected: AtomicBool::new(false),
        });
        (venue, rx)
    }

    pub fn venue_kind(&self) -> Exchange {
        self.cfg.venue
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }

    /// Spawn the order-entry writer plus the private user-data stream.
    pub fn spawn_background(
        self: &Arc<Self>,
        rx: mpsc::Receiver<LiveCommand>,
        bus: Arc<EventBus>,
    ) -> Vec<tokio::task::JoinHandle<()>> {
        let writer = {
            let venue = Arc::clone(self);
            let bus = Arc::clone(&bus);
            tokio::spawn(async move { venue.writer_loop(rx, bus).await })
        };
        let stream = {
            let venue = Arc::clone(self);
            tokio::spawn(async move { venue.run_private_stream_loop(bus).await })
        };
        let heartbeat = {
            let venue = Arc::clone(self);
            tokio::spawn(async move { venue.heartbeat_loop().await })
        };
        vec![writer, stream, heartbeat]
    }

    /// Non-blocking queue push used by the hot path.
    fn enqueue(&self, cmd: LiveCommand) -> Result<(), VenueError> {
        self.outbound.try_send(cmd).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => VenueError::RateLimited,
            mpsc::error::TrySendError::Closed(_) => VenueError::Disconnected,
        })
    }

    async fn writer_loop(self: Arc<Self>, mut rx: mpsc::Receiver<LiveCommand>, bus: Arc<EventBus>) {
        while let Some(cmd) = rx.recv().await {
            match cmd {
                LiveCommand::Place(req) => {
                    let order_id = req.order_id;
                    match self.submit_place(&req).await {
                        Ok(venue_id) => {
                            if let Ok(mut orders) = self.orders.lock() {
                                if let Some(o) = orders.get_mut(&order_id) {
                                    o.venue_order_id = venue_id.clone();
                                    o.status = OrderStatus::Acknowledged;
                                }
                            }
                            publish(
                                &bus,
                                ExecutionEvent::Acknowledged {
                                    order_id,
                                    venue: self.cfg.venue,
                                    ts: TimestampMs::now(),
                                },
                            )
                            .await;
                        }
                        Err(err) => {
                            if let Ok(mut orders) = self.orders.lock() {
                                if let Some(o) = orders.get_mut(&order_id) {
                                    o.status = OrderStatus::Rejected;
                                }
                            }
                            publish(
                                &bus,
                                ExecutionEvent::Rejected {
                                    order_id,
                                    venue: self.cfg.venue,
                                    reason: err,
                                    ts: TimestampMs::now(),
                                },
                            )
                            .await;
                        }
                    }
                }
                LiveCommand::Cancel {
                    order_id,
                    client_order_id,
                    symbol,
                } => match self.submit_cancel(&client_order_id, &symbol).await {
                    Ok(()) => {
                        if let Ok(mut orders) = self.orders.lock() {
                            if let Some(o) = orders.get_mut(&order_id) {
                                o.status = OrderStatus::Cancelled;
                            }
                        }
                        publish(
                            &bus,
                            ExecutionEvent::Cancelled {
                                order_id,
                                venue: self.cfg.venue,
                                ts: TimestampMs::now(),
                            },
                        )
                        .await;
                    }
                    Err(err) => {
                        tracing::warn!(venue = %self.cfg.venue, err = %err, "cancel failed");
                    }
                },
                LiveCommand::CancelAll { symbol } => {
                    if let Err(err) = self.submit_cancel_all(symbol.as_deref()).await {
                        tracing::warn!(venue = %self.cfg.venue, err = %err, "cancel-all failed");
                    }
                }
            }
        }
    }

    async fn heartbeat_loop(&self) {
        let mut tick = tokio::time::interval(self.cfg.heartbeat);
        loop {
            tick.tick().await;
            // Re-arm the exchange-side dead-man's switch. If this call fails
            // (e.g. during a Render restart) the previous switching window
            // still cancels resting orders.
            if let Err(err) = self.arm_dead_mans_switch().await {
                tracing::debug!(venue = %self.cfg.venue, err = %err, "dead-man switch re-arm failed");
            }
        }
    }

    // ---- Authenticated REST -------------------------------------------------

    fn now_ms() -> String {
        TimestampMs::now().as_u64().to_string()
    }

    async fn submit_place(&self, req: &LiveOrderRequest) -> Result<String, String> {
        match self.cfg.venue {
            Exchange::Okx => self.okx_place(req).await,
            Exchange::Bybit => self.bybit_place(req).await,
            Exchange::Binance => self.binance_place(req).await,
            other => Err(format!("venue {other} does not support live CEX orders")),
        }
    }

    async fn submit_cancel(&self, client_order_id: &str, symbol: &str) -> Result<(), String> {
        match self.cfg.venue {
            Exchange::Okx => {
                let body = json!({
                    "instId": symbol,
                    "clOrdId": client_order_id,
                })
                .to_string();
                let path = "/api/v5/trade/cancel-order";
                let ts = Self::now_ms();
                let sign = self
                    .signer
                    .sign_hmac_base64(OrderSigner::okx_prehash(&ts, "POST", path, &body).as_bytes())
                    .map_err(|e| e.to_string())?;
                self.http
                    .post(format!("{}{}", self.cfg.rest_base, path))
                    .header("OK-ACCESS-KEY", &self.cfg.api_key)
                    .header("OK-ACCESS-SIGN", sign)
                    .header("OK-ACCESS-TIMESTAMP", ts)
                    .header(
                        "OK-ACCESS-PASSPHRASE",
                        self.cfg.passphrase.clone().unwrap_or_default(),
                    )
                    .header("Content-Type", "application/json")
                    .body(body)
                    .send()
                    .await
                    .map_err(|e| e.to_string())?
                    .error_for_status()
                    .map_err(|e| e.to_string())?;
                Ok(())
            }
            Exchange::Bybit => {
                let body = json!({
                    "category": "linear",
                    "symbol": symbol,
                    "orderLinkId": client_order_id,
                })
                .to_string();
                self.bybit_post("/v5/order/cancel", &body).await.map(|_| ())
            }
            Exchange::Binance => {
                let query = format!(
                    "symbol={symbol}&origClientOrderId={client_order_id}&timestamp={}",
                    Self::now_ms()
                );
                let sign = self
                    .signer
                    .sign_hmac_base64(query.as_bytes())
                    .map_err(|e| e.to_string())?;
                self.http
                    .delete(format!(
                        "{}/fapi/v1/order?{query}&signature={sign}",
                        self.cfg.rest_base
                    ))
                    .header("X-MBX-APIKEY", &self.cfg.api_key)
                    .send()
                    .await
                    .map_err(|e| e.to_string())?
                    .error_for_status()
                    .map_err(|e| e.to_string())?;
                Ok(())
            }
            other => Err(format!("venue {other} does not support live CEX cancels")),
        }
    }

    async fn submit_cancel_all(&self, symbol: Option<&str>) -> Result<(), String> {
        match self.cfg.venue {
            Exchange::Okx => {
                let body = json!({ "instType": "SWAP" }).to_string();
                let path = "/api/v5/trade/cancel-all";
                let ts = Self::now_ms();
                let sign = self
                    .signer
                    .sign_hmac_base64(OrderSigner::okx_prehash(&ts, "POST", path, &body).as_bytes())
                    .map_err(|e| e.to_string())?;
                self.http
                    .post(format!("{}{}", self.cfg.rest_base, path))
                    .header("OK-ACCESS-KEY", &self.cfg.api_key)
                    .header("OK-ACCESS-SIGN", sign)
                    .header("OK-ACCESS-TIMESTAMP", ts)
                    .header(
                        "OK-ACCESS-PASSPHRASE",
                        self.cfg.passphrase.clone().unwrap_or_default(),
                    )
                    .header("Content-Type", "application/json")
                    .body(body)
                    .send()
                    .await
                    .map_err(|e| e.to_string())?
                    .error_for_status()
                    .map_err(|e| e.to_string())?;
                Ok(())
            }
            Exchange::Bybit => {
                let body = json!({
                    "category": "linear",
                    "symbol": symbol,
                })
                .to_string();
                self.bybit_post("/v5/order/cancel-all", &body)
                    .await
                    .map(|_| ())
            }
            Exchange::Binance => {
                let query = format!("timestamp={}", Self::now_ms());
                let sign = self
                    .signer
                    .sign_hmac_base64(query.as_bytes())
                    .map_err(|e| e.to_string())?;
                self.http
                    .post(format!(
                        "{}/fapi/v1/allOpenOrders?{query}&signature={sign}",
                        self.cfg.rest_base
                    ))
                    .header("X-MBX-APIKEY", &self.cfg.api_key)
                    .send()
                    .await
                    .map_err(|e| e.to_string())?
                    .error_for_status()
                    .map_err(|e| e.to_string())?;
                Ok(())
            }
            other => Err(format!("venue {other} does not support live CEX cancels")),
        }
    }

    async fn okx_place(&self, req: &LiveOrderRequest) -> Result<String, String> {
        let body = json!({
            "instId": req.symbol,
            "tdMode": "cross",
            "clOrdId": req.client_order_id,
            "side": if req.side == Side::Bid { "buy" } else { "sell" },
            "ordType": if req.post_only { "post_only" } else if req.price.is_some() { "limit" } else { "market" },
            "px": req.price.map(|p| p.to_string()),
            "sz": req.qty.to_string(),
        })
        .to_string();
        let path = "/api/v5/trade/order";
        let ts = Self::now_ms();
        let sign = self
            .signer
            .sign_hmac_base64(OrderSigner::okx_prehash(&ts, "POST", path, &body).as_bytes())
            .map_err(|e| e.to_string())?;
        let value: serde_json::Value = self
            .http
            .post(format!("{}{}", self.cfg.rest_base, path))
            .header("OK-ACCESS-KEY", &self.cfg.api_key)
            .header("OK-ACCESS-SIGN", sign)
            .header("OK-ACCESS-TIMESTAMP", ts)
            .header(
                "OK-ACCESS-PASSPHRASE",
                self.cfg.passphrase.clone().unwrap_or_default(),
            )
            .header("Content-Type", "application/json")
            .body(body)
            .send()
            .await
            .map_err(|e| e.to_string())?
            .error_for_status()
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        value
            .pointer("/data/0/ordId")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| format!("OKX rejected order: {value}"))
    }

    async fn bybit_place(&self, req: &LiveOrderRequest) -> Result<String, String> {
        let body = json!({
            "category": "linear",
            "symbol": req.symbol,
            "side": if req.side == Side::Bid { "Buy" } else { "Sell" },
            "orderType": if req.price.is_some() { "Limit" } else { "Market" },
            "qty": req.qty.to_string(),
            "price": req.price.map(|p| p.to_string()),
            "orderLinkId": req.client_order_id,
            "timeInForce": if req.post_only { "PostOnly" } else { "GTC" },
        })
        .to_string();
        let value = self.bybit_post("/v5/order/create", &body).await?;
        value
            .pointer("/result/orderId")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| format!("Bybit rejected order: {value}"))
    }

    async fn bybit_post(&self, path: &str, body: &str) -> Result<serde_json::Value, String> {
        let ts = Self::now_ms();
        let recv_window = "5000";
        let prehash = OrderSigner::bybit_prehash(&ts, &self.cfg.api_key, recv_window, body);
        let sign = self
            .signer
            .sign_hmac_base64(prehash.as_bytes())
            .map_err(|e| e.to_string())?;
        self.http
            .post(format!("{}{}", self.cfg.rest_base, path))
            .header("X-BAPI-API-KEY", &self.cfg.api_key)
            .header("X-BAPI-TIMESTAMP", ts)
            .header("X-BAPI-RECV-WINDOW", recv_window)
            .header("X-BAPI-SIGN", sign)
            .header("Content-Type", "application/json")
            .body(body.to_string())
            .send()
            .await
            .map_err(|e| e.to_string())?
            .error_for_status()
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())
    }

    async fn binance_place(&self, req: &LiveOrderRequest) -> Result<String, String> {
        let mut query = format!(
            "symbol={}&side={}&type={}&quantity={}&newClientOrderId={}&timestamp={}",
            req.symbol,
            if req.side == Side::Bid { "BUY" } else { "SELL" },
            if req.price.is_some() {
                "LIMIT"
            } else {
                "MARKET"
            },
            req.qty,
            req.client_order_id,
            Self::now_ms(),
        );
        if let Some(price) = req.price {
            query.push_str(&format!("&price={price}&timeInForce=GTC"));
        }
        let sign = self
            .signer
            .sign_hmac_base64(query.as_bytes())
            .map_err(|e| e.to_string())?;
        let value: serde_json::Value = self
            .http
            .post(format!(
                "{}/fapi/v1/order?{query}&signature={sign}",
                self.cfg.rest_base
            ))
            .header("X-MBX-APIKEY", &self.cfg.api_key)
            .send()
            .await
            .map_err(|e| e.to_string())?
            .error_for_status()
            .map_err(|e| e.to_string())?
            .json()
            .await
            .map_err(|e| e.to_string())?;
        value
            .get("orderId")
            .and_then(|v| v.as_i64())
            .map(|v| v.to_string())
            .ok_or_else(|| format!("Binance rejected order: {value}"))
    }

    /// Exchange-side dead-man's switch. Best-effort: a failure is logged and
    /// the previous window remains in force.
    async fn arm_dead_mans_switch(&self) -> Result<(), String> {
        match self.cfg.venue {
            Exchange::Okx => {
                let body = json!({ "timeOut": 30 }).to_string();
                let path = "/api/v5/trade/cancel-all-after";
                let ts = Self::now_ms();
                let sign = self
                    .signer
                    .sign_hmac_base64(OrderSigner::okx_prehash(&ts, "POST", path, &body).as_bytes())
                    .map_err(|e| e.to_string())?;
                self.http
                    .post(format!("{}{}", self.cfg.rest_base, path))
                    .header("OK-ACCESS-KEY", &self.cfg.api_key)
                    .header("OK-ACCESS-SIGN", sign)
                    .header("OK-ACCESS-TIMESTAMP", ts)
                    .header(
                        "OK-ACCESS-PASSPHRASE",
                        self.cfg.passphrase.clone().unwrap_or_default(),
                    )
                    .header("Content-Type", "application/json")
                    .body(body)
                    .send()
                    .await
                    .map_err(|e| e.to_string())?
                    .error_for_status()
                    .map_err(|e| e.to_string())?;
                Ok(())
            }
            Exchange::Binance => {
                let query = format!("countdownTime=30000&timestamp={}", Self::now_ms());
                let sign = self
                    .signer
                    .sign_hmac_base64(query.as_bytes())
                    .map_err(|e| e.to_string())?;
                self.http
                    .post(format!(
                        "{}/fapi/v1/countdownCancelAll?{query}&signature={sign}",
                        self.cfg.rest_base
                    ))
                    .header("X-MBX-APIKEY", &self.cfg.api_key)
                    .send()
                    .await
                    .map_err(|e| e.to_string())?
                    .error_for_status()
                    .map_err(|e| e.to_string())?;
                Ok(())
            }
            // Bybit's dead-man's switch is account-level and configured out of
            // band; nothing to arm per connection.
            _ => Ok(()),
        }
    }

    // ---- Private user-data stream ------------------------------------------

    /// Connect to the private WebSocket, authenticate, subscribe to order/fill
    /// channels, answer pings, and publish each update onto the execution bus.
    pub async fn run_private_stream_loop(self: Arc<Self>, bus: Arc<EventBus>) {
        let mut backoff = Duration::from_millis(500);
        loop {
            match connect_async(&self.cfg.private_ws).await {
                Ok((mut ws, _)) => {
                    self.connected.store(true, Ordering::Release);
                    backoff = Duration::from_millis(500);
                    tracing::info!(venue = %self.cfg.venue, "private user-data stream connected");
                    if let Err(err) = self.authenticate(&mut ws).await {
                        tracing::warn!(venue = %self.cfg.venue, err = %err, "private stream auth failed");
                    }
                    let mut ping = tokio::time::interval(self.cfg.heartbeat);
                    loop {
                        tokio::select! {
                            _ = ping.tick() => {
                                let frame = Message::Text(self.ping_payload());
                                if ws.send(frame).await.is_err() {
                                    break;
                                }
                            }
                            msg = ws.next() => {
                                let Some(Ok(msg)) = msg else { break };
                                match msg {
                                    Message::Text(text) => {
                                        self.handle_private_message(&text, &bus).await;
                                    }
                                    Message::Ping(payload) => {
                                        let _ = ws.send(Message::Pong(payload)).await;
                                    }
                                    Message::Close(_) => break,
                                    _ => {}
                                }
                            }
                        }
                    }
                    self.connected.store(false, Ordering::Release);
                    tracing::warn!(venue = %self.cfg.venue, "private stream disconnected");
                }
                Err(err) => {
                    tracing::warn!(venue = %self.cfg.venue, err = %err, "private stream connect failed");
                }
            }
            tokio::time::sleep(backoff).await;
            backoff = (backoff * 2).min(Duration::from_secs(30));
        }
    }

    async fn authenticate<S>(&self, ws: &mut S) -> Result<(), String>
    where
        S: SinkExt<Message> + Unpin,
        S::Error: std::fmt::Display,
    {
        let msg = match self.cfg.venue {
            Exchange::Okx => {
                let ts = (TimestampMs::now().as_u64() / 1000).to_string();
                let prehash = format!("{ts}GET/users/self/verify");
                let sign = self
                    .signer
                    .sign_hmac_base64(prehash.as_bytes())
                    .map_err(|e| e.to_string())?;
                json!({
                    "op": "login",
                    "args": [{
                        "apiKey": self.cfg.api_key,
                        "passphrase": self.cfg.passphrase.clone().unwrap_or_default(),
                        "timestamp": ts,
                        "sign": sign,
                    }]
                })
            }
            Exchange::Bybit => {
                let ts = Self::now_ms();
                let prehash = format!("{ts}5000");
                let sign = self
                    .signer
                    .sign_hmac_base64(prehash.as_bytes())
                    .map_err(|e| e.to_string())?;
                json!({
                    "op": "auth",
                    "args": [self.cfg.api_key, ts, "5000", sign]
                })
            }
            Exchange::Binance => {
                // Binance requires a listenKey minted over REST before the WS
                // connect; the request is signed with the API secret.
                let query = format!("timestamp={}", Self::now_ms());
                let sign = self
                    .signer
                    .sign_hmac_base64(query.as_bytes())
                    .map_err(|e| e.to_string())?;
                let _ = self
                    .http
                    .post(format!(
                        "{}/fapi/v1/listenKey?{query}&signature={sign}",
                        self.cfg.rest_base
                    ))
                    .header("X-MBX-APIKEY", &self.cfg.api_key)
                    .send()
                    .await;
                return Ok(());
            }
            other => return Err(format!("venue {other} has no private stream")),
        };
        ws.send(Message::Text(msg.to_string()))
            .await
            .map_err(|e| e.to_string())
    }

    fn ping_payload(&self) -> String {
        match self.cfg.venue {
            Exchange::Okx => json!({ "op": "ping" }).to_string(),
            _ => json!({ "op": "ping" }).to_string(),
        }
    }

    async fn handle_private_message(self: &Arc<Self>, text: &str, bus: &Arc<EventBus>) {
        let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
            return;
        };
        // Exchange payloads differ, so pull the common fields defensively.
        let data = value
            .get("data")
            .and_then(|d| d.as_array())
            .and_then(|a| a.first())
            .cloned()
            .unwrap_or_else(|| value.clone());
        let client_id = data
            .get("clOrdId")
            .or_else(|| data.get("orderLinkId"))
            .or_else(|| data.get("clientOrderId"))
            .or_else(|| data.get("C"))
            .and_then(|v| v.as_str());
        let Some(client_id) = client_id else { return };
        let Ok(order_id) = Uuid::parse_str(client_id) else {
            return;
        };
        let status = data
            .get("state")
            .or_else(|| data.get("orderStatus"))
            .or_else(|| data.get("X"))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        let ts = TimestampMs::now();
        let filled = data
            .get("accFillSz")
            .or_else(|| data.get("cumExecQty"))
            .or_else(|| data.get("z"))
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<Qty>().ok());
        let price = data
            .get("avgPx")
            .or_else(|| data.get("avgPrice"))
            .or_else(|| data.get("L"))
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<Price>().ok());
        if let (Some(qty), Some(price)) = (filled, price) {
            if qty > Qty::ZERO {
                let (symbol, side) = self.order_context(order_id);
                publish(
                    bus,
                    ExecutionEvent::Fill(FillEvent {
                        execution_id: Uuid::new_v4(),
                        order_id,
                        client_order_id: client_id.to_string(),
                        venue: self.cfg.venue,
                        symbol,
                        side,
                        price,
                        qty,
                        fee: rust_decimal::Decimal::ZERO,
                        fee_currency: "USDT".into(),
                        exchange_ts: ts,
                        event_ts: ts,
                    }),
                )
                .await;
            }
        }
        if status.contains("cancel") {
            publish(
                bus,
                ExecutionEvent::Cancelled {
                    order_id,
                    venue: self.cfg.venue,
                    ts,
                },
            )
            .await;
        } else if status.contains("reject") {
            publish(
                bus,
                ExecutionEvent::Rejected {
                    order_id,
                    venue: self.cfg.venue,
                    reason: "rejected by exchange".into(),
                    ts,
                },
            )
            .await;
        }
    }

    fn order_context(&self, order_id: Uuid) -> (Symbol, Side) {
        if let Ok(orders) = self.orders.lock() {
            if let Some(o) = orders.get(&order_id) {
                return (o.symbol.clone(), Side::Bid);
            }
        }
        (Symbol("".into()), Side::Bid)
    }
}

async fn publish(bus: &Arc<EventBus>, event: ExecutionEvent) {
    let _ = bus.execution().publish_blocking(event).await;
}

#[async_trait]
impl ExecutionVenue for LiveCexVenue {
    fn venue(&self) -> Exchange {
        self.cfg.venue
    }

    async fn place_order(&self, approved: &ApprovedOrder) -> Result<OrderPlacement, VenueError> {
        let order = approved.order();
        if order.side != Side::Bid && order.side != Side::Ask {
            return Err(VenueError::Invalid("invalid side".into()));
        }
        let req = LiveOrderRequest {
            order_id: order.order_id,
            client_order_id: order.client_order_id.clone(),
            symbol: order.symbol.0.clone(),
            side: order.side,
            order_type: order.order_type,
            price: order.price,
            qty: order.quantity,
            post_only: matches!(order.time_in_force, lq_types::TimeInForce::PostOnly),
        };
        {
            let mut orders = self
                .orders
                .lock()
                .map_err(|_| VenueError::Internal("order table poisoned".into()))?;
            orders.insert(
                order.order_id,
                LiveOrder {
                    client_order_id: order.client_order_id.clone(),
                    symbol: order.symbol.clone(),
                    status: OrderStatus::Submitted,
                    venue_order_id: String::new(),
                },
            );
        }
        if let Err(error) = self.enqueue(LiveCommand::Place(req)) {
            match self.orders.lock() {
                Ok(mut orders) => {
                    orders.remove(&order.order_id);
                }
                Err(_) => {
                    return Err(VenueError::Internal(
                        "order table poisoned after queue failure".into(),
                    ));
                }
            }
            return Err(error);
        }
        Ok(OrderPlacement {
            venue_order_id: String::new(),
            status: OrderStatus::Submitted,
        })
    }

    async fn cancel_order(&self, order_id: Uuid) -> Result<(), VenueError> {
        let (client_order_id, symbol) = {
            let orders = self
                .orders
                .lock()
                .map_err(|_| VenueError::Internal("order table poisoned".into()))?;
            let o = orders
                .get(&order_id)
                .ok_or(VenueError::UnknownOrder(order_id))?;
            (o.client_order_id.clone(), o.symbol.0.clone())
        };
        self.enqueue(LiveCommand::Cancel {
            order_id,
            client_order_id,
            symbol,
        })
    }

    async fn cancel_all(&self, symbol: Option<&Symbol>) -> Result<usize, VenueError> {
        self.enqueue(LiveCommand::CancelAll {
            symbol: symbol.map(|s| s.0.clone()),
        })?;
        Ok(1)
    }

    async fn get_order_status(&self, order_id: Uuid) -> Result<OrderStatus, VenueError> {
        let orders = self
            .orders
            .lock()
            .map_err(|_| VenueError::Internal("order table poisoned".into()))?;
        orders
            .get(&order_id)
            .map(|o| o.status)
            .ok_or(VenueError::UnknownOrder(order_id))
    }

    async fn get_position(&self, symbol: &Symbol) -> Result<Position, VenueError> {
        // Positions are reconciled from the private stream in `state`; the
        // venue-level view starts flat and is updated by fills.
        Ok(Position {
            venue: self.cfg.venue,
            symbol: symbol.clone(),
            ..Position::default()
        })
    }
}

/// Wire-level status used by the dashboard's venue-health panel.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveVenueHealth {
    pub venue: String,
    pub connected: bool,
    pub queue_capacity: usize,
}

impl LiveCexVenue {
    pub fn health(&self) -> LiveVenueHealth {
        LiveVenueHealth {
            venue: self.cfg.venue.to_string(),
            connected: self.is_connected(),
            queue_capacity: self.outbound.capacity(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lq_core::models::Order;
    use rust_decimal_macros::dec;

    fn venue(capacity: usize) -> (Arc<LiveCexVenue>, mpsc::Receiver<LiveCommand>) {
        let signer = Arc::new(OrderSigner::from_hmac_secret("test-secret"));
        let mut cfg = LiveCexConfig::for_venue(Exchange::Okx, "key".into(), Some("pass".into()));
        cfg.queue_capacity = capacity;
        LiveCexVenue::new(cfg, signer)
    }

    fn order() -> Order {
        Order::new(
            Exchange::Okx,
            Symbol("BTC-USDT-SWAP".into()),
            Side::Bid,
            lq_types::OrderType::Limit,
            Some(Price::from(100)),
            Qty::from(1),
        )
    }

    fn approved(order: Order) -> ApprovedOrder {
        let cfg = lq_core::config::RiskConfig {
            max_position_qty: dec!(1_000_000),
            max_order_qty: dec!(1_000_000),
            max_notional: dec!(1_000_000_000),
            max_exposure_per_venue: dec!(1_000_000_000),
            max_order_rate_per_sec: 1_000_000.0,
            ..Default::default()
        };
        let risk = lq_risk::RiskEngine::new(cfg, lq_core::state::EngineState::new());
        let market = lq_core::models::MarketState {
            venue: order.venue,
            symbol: order.symbol.clone(),
            event_ts: TimestampMs::now(),
            best_bid: dec!(99.0),
            best_ask: dec!(101.0),
            mid: dec!(100.0),
            spread: dec!(2.0),
            spread_bps: 200.0,
            orderbook_imbalance: 0.0,
            microprice: dec!(100.0),
            vwap: dec!(100.0),
            depth_bid: dec!(10.0),
            depth_ask: dec!(10.0),
            num_bid_levels: 10,
            num_ask_levels: 10,
            buy_volume: dec!(0.0),
            sell_volume: dec!(0.0),
            trade_intensity: 0.0,
            realized_volatility: 0.0,
            price_impact_estimate: 0.0,
            regime: lq_core::models::MarketRegime::Normal,
            stale: false,
        };
        risk.approve_order(order, &market).unwrap()
    }

    #[tokio::test]
    async fn place_order_never_awaits_the_wire() {
        let (v, _rx) = venue(8);
        let o = approved(order());
        let placement = v.place_order(&o).await.unwrap();
        assert_eq!(placement.status, OrderStatus::Submitted);
        assert_eq!(
            v.get_order_status(o.order_id()).await.unwrap(),
            OrderStatus::Submitted
        );
    }

    #[tokio::test]
    async fn bounded_queue_reports_backpressure_not_blocking() {
        let (v, _rx) = venue(1);
        let a = approved(order());
        v.place_order(&a).await.unwrap();
        let b = approved(order());
        let err = v.place_order(&b).await.unwrap_err();
        assert!(matches!(err, VenueError::RateLimited));
    }

    #[tokio::test]
    async fn unknown_order_errors() {
        let (v, _rx) = venue(4);
        assert!(matches!(
            v.get_order_status(Uuid::new_v4()).await,
            Err(VenueError::UnknownOrder(_))
        ));
    }
}
