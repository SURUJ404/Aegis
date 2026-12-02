//! Axum HTTP surface for a Raft node.
//!
//! Peer RPCs (`/raft-*`) and the client API (`/v1/*`) share one listener for
//! simplicity in this paper cluster. `/v1/write` is leader-only; followers
//! answer `not_leader` with the leader address rather than proxying, because
//! forwarding must not hide which node owns the committed write path.

use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use openraft::error::InstallSnapshotError;
use openraft::raft::{
    AppendEntriesRequest, AppendEntriesResponse, InstallSnapshotRequest, InstallSnapshotResponse,
    VoteRequest, VoteResponse,
};
use serde::Deserialize;

use crate::node::{HashView, NodeStatus, RaftNode, VerifyReport, WriteOutcome};
use crate::types::{typ, Command, NodeId, TypeConfig};

pub type SharedNode = Arc<RaftNode>;

#[derive(Clone)]
pub struct AppState {
    pub node: SharedNode,
    pub test_hooks: bool,
}

pub fn router(node: SharedNode, test_hooks: bool) -> Router {
    let state = AppState { node, test_hooks };

    let mut router = Router::new()
        // openraft peer RPCs
        .route("/raft-vote", post(vote))
        .route("/raft-append", post(append))
        .route("/raft-snapshot", post(snapshot))
        // client / operator API
        .route("/healthz", get(health))
        .route("/v1/init", post(init))
        .route("/v1/write", post(write))
        .route("/v1/status", get(status))
        .route("/v1/hash", get(hash))
        .route("/v1/verify", get(verify));

    // Test-only mutation hooks. They are not compiled out, but the ordinary
    // node binary never enables them; without the flag the route does not
    // exist.
    if test_hooks {
        router = router.route("/test/inject-divergence", post(inject_divergence));
    }
    router.with_state(state)
}

async fn vote(
    State(state): State<AppState>,
    Json(req): Json<VoteRequest<NodeId>>,
) -> Json<Result<VoteResponse<NodeId>, typ::RaftError>> {
    Json(state.node.raft.vote(req).await)
}

async fn append(
    State(state): State<AppState>,
    Json(req): Json<AppendEntriesRequest<TypeConfig>>,
) -> Json<Result<AppendEntriesResponse<NodeId>, typ::RaftError>> {
    Json(state.node.raft.append_entries(req).await)
}

async fn snapshot(
    State(state): State<AppState>,
    Json(req): Json<InstallSnapshotRequest<TypeConfig>>,
) -> Json<Result<InstallSnapshotResponse<NodeId>, typ::RaftError<InstallSnapshotError>>> {
    Json(state.node.raft.install_snapshot(req).await)
}

async fn health() -> &'static str {
    "ok"
}

async fn init(State(state): State<AppState>) -> Response {
    match state.node.initialize().await {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({ "initialized": true })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e.to_string() })),
        )
            .into_response(),
    }
}

async fn write(State(state): State<AppState>, Json(command): Json<Command>) -> Response {
    let outcome = state.node.write(command).await;
    let code = match &outcome {
        WriteOutcome::Committed(_) => StatusCode::OK,
        WriteOutcome::NotLeader { .. } => StatusCode::CONFLICT,
        WriteOutcome::Diverged { .. } => StatusCode::SERVICE_UNAVAILABLE,
        WriteOutcome::Unavailable { .. } => StatusCode::SERVICE_UNAVAILABLE,
    };
    (code, Json(outcome)).into_response()
}

async fn status(State(state): State<AppState>) -> Json<NodeStatus> {
    Json(state.node.status())
}

async fn hash(State(state): State<AppState>) -> Json<HashView> {
    Json(state.node.local_hash())
}

async fn verify(State(state): State<AppState>) -> Json<VerifyReport> {
    Json(state.node.verify_hashes().await)
}

#[derive(Deserialize)]
struct InjectDivergence {
    market: lq_sequencer::MarketId,
}

async fn inject_divergence(
    State(state): State<AppState>,
    Json(req): Json<InjectDivergence>,
) -> Response {
    if !state.test_hooks {
        return StatusCode::NOT_FOUND.into_response();
    }
    match state.node.inject_divergence_for_test(req.market) {
        Ok(()) => (
            StatusCode::OK,
            Json(serde_json::json!({ "injected": true })),
        )
            .into_response(),
        Err(e) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(serde_json::json!({ "error": e })),
        )
            .into_response(),
    }
}
