//! Read-only REST + WebSocket service over the indexer projection.

use std::sync::Arc;

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, Query, State};
use axum::http::{header, HeaderValue};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use uuid::Uuid;

use crate::indexer::Indexer;

#[derive(Debug, Deserialize)]
pub struct OrderQuery {
    pub subaccount: Option<u64>,
    pub market: Option<String>,
    #[serde(default = "default_limit")]
    pub limit: usize,
}

fn default_limit() -> usize {
    200
}

#[derive(Debug, Deserialize)]
pub struct FillQuery {
    pub market: Option<String>,
    #[serde(default = "default_fill_limit")]
    pub limit: usize,
}

fn default_fill_limit() -> usize {
    500
}

#[derive(Debug, Deserialize)]
pub struct PositionQuery {
    pub subaccount: Option<u64>,
}

/// Build the indexer HTTP/WS router.
pub fn router(indexer: Arc<Indexer>) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/health", get(healthz))
        .route("/v1/status", get(status))
        .route("/v1/sequence", get(sequence))
        .route("/v1/orders", get(orders))
        .route("/v1/orders/{id}", get(order))
        .route("/v1/fills", get(fills))
        .route("/v1/positions", get(positions))
        .route("/metrics", get(metrics))
        .route("/v1/ws", get(ws_upgrade))
        .layer(axum::middleware::from_fn(cors))
        .with_state(indexer)
}

async fn cors(req: axum::extract::Request, next: Next) -> Response {
    let mut response = next.run(req).await;
    let headers = response.headers_mut();
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("content-type"),
    );
    response
}

async fn healthz() -> &'static str {
    "ok"
}

async fn status(State(indexer): State<Arc<Indexer>>) -> impl IntoResponse {
    Json(indexer.status().await)
}

async fn sequence(State(indexer): State<Arc<Indexer>>) -> impl IntoResponse {
    let projection = indexer.projection().await;
    Json(serde_json::json!({
        "last_global_seq": projection.last_global_seq,
        "state_hash": projection.state_hash,
        "markets": projection.markets,
    }))
}

async fn orders(
    State(indexer): State<Arc<Indexer>>,
    Query(query): Query<OrderQuery>,
) -> impl IntoResponse {
    let projection = indexer.projection().await;
    let mut orders = projection.orders_for(query.subaccount, query.market.as_deref());
    orders.truncate(query.limit.min(5_000));
    Json(serde_json::json!({ "orders": orders }))
}

async fn order(State(indexer): State<Arc<Indexer>>, Path(id): Path<String>) -> Response {
    let Ok(id) = Uuid::parse_str(&id) else {
        return (axum::http::StatusCode::BAD_REQUEST, "invalid order id").into_response();
    };
    let projection = indexer.projection().await;
    match projection.order(id) {
        Some(order) => Json(order).into_response(),
        None => (axum::http::StatusCode::NOT_FOUND, "unknown order").into_response(),
    }
}

async fn fills(
    State(indexer): State<Arc<Indexer>>,
    Query(query): Query<FillQuery>,
) -> impl IntoResponse {
    let projection = indexer.projection().await;
    let fills = projection.recent_fills(query.market.as_deref(), query.limit.min(5_000));
    Json(serde_json::json!({ "fills": fills }))
}

async fn positions(
    State(indexer): State<Arc<Indexer>>,
    Query(query): Query<PositionQuery>,
) -> impl IntoResponse {
    let projection = indexer.projection().await;
    let positions = projection.positions_for(query.subaccount);
    Json(serde_json::json!({ "positions": positions }))
}

async fn metrics(State(indexer): State<Arc<Indexer>>) -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        indexer.metrics().render_prometheus(),
    )
}

async fn ws_upgrade(ws: WebSocketUpgrade, State(indexer): State<Arc<Indexer>>) -> Response {
    ws.on_upgrade(move |socket| ws_loop(socket, indexer))
}

async fn ws_loop(mut socket: WebSocket, indexer: Arc<Indexer>) {
    let mut rx = indexer.subscribe();
    let snapshot = serde_json::json!({
        "type": "snapshot",
        "status": indexer.status().await,
    });
    if socket
        .send(Message::Text(snapshot.to_string().into()))
        .await
        .is_err()
    {
        return;
    }
    loop {
        tokio::select! {
            message = socket.recv() => {
                match message {
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(Message::Ping(payload))) => {
                        if socket.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(_)) => {}
                    Some(Err(_)) => break,
                }
            }
            envelope = rx.recv() => {
                match envelope {
                    Ok(text) => {
                        if socket.send(Message::Text(text.into())).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                        let notice = serde_json::json!({
                            "type": "lagged",
                            "skipped": skipped,
                        });
                        if socket.send(Message::Text(notice.to_string().into())).await.is_err() {
                            break;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    }
}
