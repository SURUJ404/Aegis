//! HTTP/WebSocket order-ingress server for the signed-order gateway.
//!
//! The server owns the only mutable handle to the sequencer in the gateway
//! process. Client routes authenticate with **client** Ed25519 signatures
//! carried inside the command envelope; operator routes authenticate with a
//! **separate** bearer token. The two credentials never overlap.
//!
//! Routes:
//!
//! | Route | Auth | Purpose |
//! |---|---|---|
//! | `GET /healthz` | none | liveness |
//! | `POST /v1/commands`, `/v1/orders` | client signature | admit one signed command |
//! | `POST /v1/orders/cancel`, `/v1/orders/replace` | client signature | typed helpers |
//! | `GET /v1/ws` | client signature per message | streaming order ingress |
//! | `GET /control/status` | operator bearer | gateway counters + sequencer hash |
//! | `POST /control/clients` | operator bearer | register/rotate a client public key |
//!
//! The process is paper-only. There is no venue adapter here; the sequencer is
//! the terminal write path.

use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

use lq_perps::PerpsState;
use lq_sequencer::{EventSink, Sequencer};

use crate::gateway::{GatewayError, GatewayReceipt, GatewayStats, OrderGateway};
use crate::order::SignedCommand;

/// Shared server state. The mutex is intentional: the sequencer is the single
/// writer and command admission is a short, non-awaiting critical section.
#[derive(Clone)]
pub struct GatewayServer {
    inner: Arc<Mutex<GatewayInner>>,
    operator_token: Option<Arc<String>>,
}

struct GatewayInner {
    gateway: OrderGateway,
    sequencer: Sequencer<PerpsState>,
    sink: Option<Arc<dyn EventSink>>,
}

/// Result payload for both HTTP and WebSocket responses.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitResponse {
    pub accepted: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub global_seq: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

impl SubmitResponse {
    pub fn accepted(receipt: GatewayReceipt) -> Self {
        Self {
            accepted: true,
            global_seq: Some(receipt.global_seq),
            code: None,
        }
    }

    pub fn rejected(err: GatewayError) -> Self {
        Self {
            accepted: false,
            global_seq: None,
            code: Some(err.code().to_owned()),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct StatusResponse {
    pub global_seq: u64,
    pub state_hash: String,
    pub stats: GatewayStats,
    pub clients: usize,
    pub operator_auth: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RegisterClientRequest {
    pub client_id: String,
    pub public_key_hex: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RegisterClientResponse {
    pub registered: bool,
    pub clients: usize,
}

#[derive(Debug, Clone, Serialize)]
struct ErrorBody {
    error: String,
    code: String,
}

impl GatewayServer {
    pub fn new(
        sequencer: Sequencer<PerpsState>,
        gateway: OrderGateway,
        operator_token: Option<String>,
    ) -> Self {
        Self::with_event_sink(sequencer, gateway, operator_token, None)
    }

    /// Like [`GatewayServer::new`] but publishes committed index events to
    /// `sink` after the WAL append. Publish failures are logged and never
    /// roll back the admitted command.
    pub fn with_event_sink(
        sequencer: Sequencer<PerpsState>,
        gateway: OrderGateway,
        operator_token: Option<String>,
        sink: Option<Arc<dyn EventSink>>,
    ) -> Self {
        Self {
            inner: Arc::new(Mutex::new(GatewayInner {
                gateway,
                sequencer,
                sink,
            })),
            operator_token: operator_token.map(Arc::new),
        }
    }

    /// Build the Axum router. All routes are relative to the server root.
    pub fn router(self) -> Router {
        Router::new()
            .route("/healthz", get(healthz))
            .route("/v1/health", get(healthz))
            .route("/v1/commands", post(admit_command))
            .route("/v1/orders", post(admit_command))
            .route("/v1/orders/cancel", post(admit_command))
            .route("/v1/orders/replace", post(admit_command))
            .route("/v1/ws", get(ws_upgrade))
            .route("/control/status", get(control_status))
            .route("/control/clients", post(control_register_client))
            .with_state(self)
    }

    /// Synchronous admission path used by handlers and integration tests.
    pub fn submit_signed(
        &self,
        signed: &SignedCommand,
        now_ms: u64,
    ) -> Result<GatewayReceipt, GatewayError> {
        let mut inner = self.inner.lock().expect("gateway mutex poisoned");
        let GatewayInner {
            gateway,
            sequencer,
            sink,
        } = &mut *inner;
        gateway.submit(signed, now_ms, &mut |market, ts_ms, payload| {
            let (entry, outputs) = sequencer
                .append_with_outputs(market, Some(ts_ms), payload)
                .map_err(|err| err.to_string())?;
            if let Some(sink) = sink {
                let envelope = sequencer.state().build_index_envelope(&entry, &outputs);
                if let Err(err) = sink.publish(envelope) {
                    tracing::warn!(%err, global_seq = entry.global_seq, "index event publish failed");
                }
            }
            Ok(entry.global_seq)
        })
    }

    pub fn stats(&self) -> GatewayStats {
        self.inner
            .lock()
            .expect("gateway mutex poisoned")
            .gateway
            .stats()
    }

    pub fn last_global_seq(&self) -> u64 {
        self.inner
            .lock()
            .expect("gateway mutex poisoned")
            .sequencer
            .last_global_seq()
    }

    pub fn state_hash(&self) -> String {
        self.inner
            .lock()
            .expect("gateway mutex poisoned")
            .sequencer
            .state_hash()
            .as_hex()
    }

    /// Read-only access to the committed state, for operator tests and the
    /// paper demo. The closure runs under the gateway mutex; do not block in it.
    pub fn inspect_state<R>(&self, f: impl FnOnce(&PerpsState) -> R) -> R {
        let inner = self.inner.lock().expect("gateway mutex poisoned");
        f(inner.sequencer.state())
    }

    pub fn register_client(&self, client_id: String, public_key_hex: &str) -> Option<usize> {
        let mut inner = self.inner.lock().expect("gateway mutex poisoned");
        if inner
            .gateway
            .keys_mut()
            .register_hex(client_id, public_key_hex)
        {
            Some(inner.gateway.keys().len())
        } else {
            None
        }
    }

    fn operator_allowed(&self, headers: &HeaderMap) -> bool {
        let Some(expected) = &self.operator_token else {
            return false;
        };
        let presented = headers
            .get(AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::trim)
            .filter(|v| !v.is_empty());
        match presented {
            Some(token) => token.as_bytes().ct_eq(expected.as_bytes()).into(),
            None => false,
        }
    }
}

/// Millisecond wall clock **at the edge only**. The state machine never reads
/// this; it uses the logical `ts_ms` carried by the command.
pub fn wall_clock_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

async fn healthz() -> &'static str {
    "ok"
}

async fn admit_command(
    State(server): State<GatewayServer>,
    Json(signed): Json<SignedCommand>,
) -> Response {
    let now = wall_clock_ms();
    match server.submit_signed(&signed, now) {
        Ok(receipt) => Json(SubmitResponse::accepted(receipt)).into_response(),
        Err(err) => rejection(err),
    }
}

fn rejection(err: GatewayError) -> Response {
    let status = match err {
        GatewayError::UnknownClient
        | GatewayError::InvalidSignature
        | GatewayError::MalformedSignature => StatusCode::UNAUTHORIZED,
        GatewayError::RateLimited => StatusCode::TOO_MANY_REQUESTS,
        GatewayError::NonceReplay => StatusCode::CONFLICT,
        GatewayError::SinkRejected => StatusCode::INTERNAL_SERVER_ERROR,
        _ => StatusCode::BAD_REQUEST,
    };
    (
        status,
        Json(ErrorBody {
            error: err.to_string(),
            code: err.code().to_owned(),
        }),
    )
        .into_response()
}

async fn control_status(State(server): State<GatewayServer>, headers: HeaderMap) -> Response {
    if !server.operator_allowed(&headers) {
        return unauthorized();
    }
    let (stats, seq, hash, clients) = {
        let inner = server.inner.lock().expect("gateway mutex poisoned");
        (
            inner.gateway.stats(),
            inner.sequencer.last_global_seq(),
            inner.sequencer.state_hash().as_hex(),
            inner.gateway.keys().len(),
        )
    };
    Json(StatusResponse {
        global_seq: seq,
        state_hash: hash,
        stats,
        clients,
        operator_auth: true,
    })
    .into_response()
}

async fn control_register_client(
    State(server): State<GatewayServer>,
    headers: HeaderMap,
    Json(req): Json<RegisterClientRequest>,
) -> Response {
    if !server.operator_allowed(&headers) {
        return unauthorized();
    }
    match server.register_client(req.client_id, &req.public_key_hex) {
        Some(clients) => Json(RegisterClientResponse {
            registered: true,
            clients,
        })
        .into_response(),
        None => (
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                error: "malformed_public_key".into(),
                code: "malformed_public_key".into(),
            }),
        )
            .into_response(),
    }
}

fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(ErrorBody {
            error: "operator authentication required".into(),
            code: "unauthorized".into(),
        }),
    )
        .into_response()
}

async fn ws_upgrade(ws: WebSocketUpgrade, State(server): State<GatewayServer>) -> Response {
    ws.on_upgrade(move |socket| ws_loop(socket, server))
}

async fn ws_loop(mut socket: WebSocket, server: GatewayServer) {
    while let Some(Ok(message)) = socket.recv().await {
        match message {
            Message::Text(text) => {
                let response = match serde_json::from_str::<SignedCommand>(&text) {
                    Ok(signed) => match server.submit_signed(&signed, wall_clock_ms()) {
                        Ok(receipt) => SubmitResponse::accepted(receipt),
                        Err(err) => SubmitResponse::rejected(err),
                    },
                    Err(_) => SubmitResponse {
                        accepted: false,
                        global_seq: None,
                        code: Some("malformed_json".into()),
                    },
                };
                if socket
                    .send(Message::Text(
                        serde_json::to_string(&response)
                            .expect("response serializes")
                            .into(),
                    ))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            Message::Close(_) => break,
            Message::Ping(_) | Message::Pong(_) | Message::Binary(_) => {}
        }
    }
}

/// Extension point for embedding the gateway in another process (used by the
/// `gateway` app). The sequencer is supplied pre-opened.
pub fn build_router(
    sequencer: Sequencer<PerpsState>,
    gateway: OrderGateway,
    operator_token: Option<String>,
) -> Router {
    build_router_with_sink(sequencer, gateway, operator_token, None)
}

/// Router variant that publishes committed index events to `sink`.
pub fn build_router_with_sink(
    sequencer: Sequencer<PerpsState>,
    gateway: OrderGateway,
    operator_token: Option<String>,
    sink: Option<Arc<dyn EventSink>>,
) -> Router {
    GatewayServer::with_event_sink(sequencer, gateway, operator_token, sink).router()
}

#[cfg(test)]
mod tests {
    use super::*;

    use axum::body::Body;
    use axum::http::Request;
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
    use ed25519_dalek::{Signer, SigningKey};
    use lq_sequencer::entry::PlaceOrderCmd;
    use lq_sequencer::IndexEventEnvelope;
    use lq_sequencer::MarketId;
    use lq_sequencer::SequencerConfig;
    use lq_types::{Exchange, OrderType, Side, Symbol, TimeInForce};
    use rust_decimal::Decimal;
    use std::sync::{Arc, Mutex};
    use tower::ServiceExt;
    use uuid::Uuid;

    use crate::order::{AuthProof, GatewayCommand};

    fn market() -> MarketId {
        MarketId::new(Exchange::Binance, "BTC-USDT".parse::<Symbol>().unwrap())
    }

    fn test_server(dir: &std::path::Path) -> (GatewayServer, SigningKey) {
        let key = SigningKey::from_bytes(&[11u8; 32]);
        let mut gw = OrderGateway::new(crate::GatewayConfig::default());
        gw.keys_mut()
            .register_hex("mm-1", &hex(&key.verifying_key().to_bytes()));
        let seq = Sequencer::open(SequencerConfig::new(dir), PerpsState::new()).unwrap();
        let server = GatewayServer::new(seq, gw, Some("operator-secret".into()));
        (server, key)
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    fn signed(key: &SigningKey, nonce: u64, ts_ms: u64) -> SignedCommand {
        let mut cmd = SignedCommand {
            market: market(),
            auth: AuthProof {
                client_id: "mm-1".into(),
                nonce,
                ts_ms,
                signature: String::new(),
            },
            command: GatewayCommand::Place {
                order: PlaceOrderCmd {
                    order_id: Uuid::from_u128(1),
                    client_order_id: "c-1".into(),
                    side: Side::Bid,
                    order_type: OrderType::Limit,
                    price: Some(Decimal::from(100)),
                    quantity: Decimal::ONE,
                    time_in_force: TimeInForce::Gtc,
                    ..Default::default()
                },
            },
        };
        let sig = key.sign(&cmd.signing_bytes());
        cmd.auth.signature = BASE64.encode(sig.to_bytes());
        cmd
    }

    #[tokio::test]
    async fn http_place_is_sequenced_and_replay_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let (server, key) = test_server(dir.path());
        let router = server.clone().router();
        let now = wall_clock_ms();

        let body = serde_json::to_vec(&signed(&key, 1, now)).unwrap();
        let req = Request::builder()
            .method("POST")
            .uri("/v1/orders")
            .header("content-type", "application/json")
            .body(Body::from(body.clone()))
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(server.last_global_seq(), 1);

        // Same nonce → conflict, no state mutation.
        let req = Request::builder()
            .method("POST")
            .uri("/v1/orders")
            .header("content-type", "application/json")
            .body(Body::from(body))
            .unwrap();
        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
        assert_eq!(server.last_global_seq(), 1);
    }

    #[tokio::test]
    async fn operator_and_client_auth_are_separate() {
        let dir = tempfile::tempdir().unwrap();
        let (server, _key) = test_server(dir.path());
        let router = server.router();

        // No operator token: control is denied.
        let req = Request::builder()
            .uri("/control/status")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            router.clone().oneshot(req).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        // Wrong token: denied.
        let req = Request::builder()
            .uri("/control/status")
            .header("authorization", "Bearer wrong")
            .body(Body::empty())
            .unwrap();
        assert_eq!(
            router.clone().oneshot(req).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );

        // Correct operator token: allowed, and a client signature is irrelevant.
        let req = Request::builder()
            .uri("/control/status")
            .header("authorization", "Bearer operator-secret")
            .body(Body::empty())
            .unwrap();
        assert_eq!(router.oneshot(req).await.unwrap().status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn malformed_and_unauthorized_orders_do_not_mutate_state() {
        let dir = tempfile::tempdir().unwrap();
        let (server, key) = test_server(dir.path());
        let router = server.clone().router();
        let now = wall_clock_ms();

        let malformed = Request::builder()
            .method("POST")
            .uri("/v1/orders")
            .header("content-type", "application/json")
            .body(Body::from("{not-json"))
            .unwrap();
        assert_eq!(
            router.clone().oneshot(malformed).await.unwrap().status(),
            StatusCode::BAD_REQUEST
        );

        let mut bad = signed(&key, 7, now);
        bad.auth.signature = BASE64.encode([0u8; 64]);
        let req = Request::builder()
            .method("POST")
            .uri("/v1/orders")
            .header("content-type", "application/json")
            .body(Body::from(serde_json::to_vec(&bad).unwrap()))
            .unwrap();
        assert_eq!(
            router.oneshot(req).await.unwrap().status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(server.last_global_seq(), 0);
    }

    #[derive(Default)]
    struct RecordingSink {
        seen: Mutex<Vec<IndexEventEnvelope>>,
    }

    impl EventSink for RecordingSink {
        fn publish(&self, envelope: IndexEventEnvelope) -> Result<(), String> {
            self.seen.lock().unwrap().push(envelope);
            Ok(())
        }
    }

    struct FailingSink;

    impl EventSink for FailingSink {
        fn publish(&self, _envelope: IndexEventEnvelope) -> Result<(), String> {
            Err("broker unavailable".into())
        }
    }

    fn sink_server(dir: &std::path::Path, sink: Arc<dyn EventSink>) -> (GatewayServer, SigningKey) {
        let key = SigningKey::from_bytes(&[11u8; 32]);
        let mut gw = OrderGateway::new(crate::GatewayConfig::default());
        gw.keys_mut()
            .register_hex("mm-1", &hex(&key.verifying_key().to_bytes()));
        let seq = Sequencer::open(SequencerConfig::new(dir), PerpsState::new()).unwrap();
        let server =
            GatewayServer::with_event_sink(seq, gw, Some("operator-secret".into()), Some(sink));
        (server, key)
    }

    #[tokio::test]
    async fn admitted_order_publishes_one_committed_envelope() {
        let dir = tempfile::tempdir().unwrap();
        let sink = Arc::new(RecordingSink::default());
        let (server, key) = sink_server(dir.path(), sink.clone());
        let router = server.clone().router();
        let now = wall_clock_ms();

        let req = Request::builder()
            .method("POST")
            .uri("/v1/orders")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&signed(&key, 1, now)).unwrap(),
            ))
            .unwrap();
        assert_eq!(router.oneshot(req).await.unwrap().status(), StatusCode::OK);

        let seen = sink.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].global_seq(), 1);
        assert_eq!(seen[0].entry.market, market());
        // Without a funded subaccount the command is still sequenced and
        // published, as a rejection rather than an order snapshot.
        assert_eq!(seen[0].orders.len() + seen[0].rejections.len(), 1);
        assert!(!seen[0].state_hash.is_empty());
    }

    #[tokio::test]
    async fn sink_failure_never_rolls_back_an_admitted_command() {
        let dir = tempfile::tempdir().unwrap();
        let (server, key) = sink_server(dir.path(), Arc::new(FailingSink));
        let router = server.clone().router();
        let now = wall_clock_ms();

        let req = Request::builder()
            .method("POST")
            .uri("/v1/orders")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::to_vec(&signed(&key, 1, now)).unwrap(),
            ))
            .unwrap();
        assert_eq!(router.oneshot(req).await.unwrap().status(), StatusCode::OK);
        // WAL + apply already happened; the publish error is only logged.
        assert_eq!(server.last_global_seq(), 1);
    }

    #[tokio::test]
    async fn operator_can_register_a_client_key() {
        let dir = tempfile::tempdir().unwrap();
        let (server, _key) = test_server(dir.path());
        let router = server.clone().router();
        let new_key = SigningKey::from_bytes(&[12u8; 32]);
        let body = serde_json::json!({
            "client_id": "mm-2",
            "public_key_hex": hex(&new_key.verifying_key().to_bytes()),
        });
        let req = Request::builder()
            .method("POST")
            .uri("/control/clients")
            .header("authorization", "Bearer operator-secret")
            .header("content-type", "application/json")
            .body(Body::from(body.to_string()))
            .unwrap();
        let resp = router.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(server.stats().admitted, 0);
    }
}
