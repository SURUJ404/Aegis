//! Paper-only multi-node Raft process for the Aegis money state machine.
//!
//! Environment (never put credentials in files):
//!
//! | Variable | Default | Meaning |
//! |---|---|---|
//! | `AEGIS_RAFT_NODE_ID` | required | unique `u64` node id |
//! | `AEGIS_RAFT_BIND` | `127.0.0.1:8100` | HTTP listen address |
//! | `AEGIS_RAFT_ADVERTISE` | same as bind | address peers/clients should use |
//! | `AEGIS_RAFT_PEERS` | self only | `id@host:port,id@host:port,...` |
//! | `AEGIS_RAFT_DATA_DIR` | `data/raft/node-<id>` | durable log/state directory |
//! | `AEGIS_RAFT_BOOTSTRAP` | `false` | initialize membership on startup |
//! | `AEGIS_RAFT_VERIFY_MS` | `1000` | hash-verification interval (`0` disables) |
//! | `AEGIS_RAFT_TEST_HOOKS` | `false` | enable `/test/inject-divergence` |
//!
//! The node replicates the deterministic `PerpsState` only. It cannot place
//! live orders and contains no venue adapter.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::{bail, Context};
use lq_consensus::{router, BasicNode, NodeConfig, RaftNode};
use tokio::net::TcpListener;
use tracing_subscriber::EnvFilter;

fn env_bool(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(v) => matches!(
            v.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        ),
        Err(_) => default,
    }
}

fn parse_peers(
    raw: &str,
    self_id: u64,
    self_addr: &str,
) -> anyhow::Result<BTreeMap<u64, BasicNode>> {
    let mut peers = BTreeMap::new();
    for part in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
        let (id, addr) = part
            .split_once('@')
            .with_context(|| format!("peer {part:?} must be id@host:port"))?;
        let id: u64 = id
            .trim()
            .parse()
            .with_context(|| format!("bad peer id {id:?}"))?;
        peers.insert(
            id,
            BasicNode {
                addr: addr.trim().to_string(),
            },
        );
    }
    peers.insert(
        self_id,
        BasicNode {
            addr: self_addr.to_string(),
        },
    );
    Ok(peers)
}

async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let node_id: u64 = std::env::var("AEGIS_RAFT_NODE_ID")
        .context("AEGIS_RAFT_NODE_ID is required")?
        .trim()
        .parse()
        .context("AEGIS_RAFT_NODE_ID must be an integer")?;
    let bind: SocketAddr = std::env::var("AEGIS_RAFT_BIND")
        .unwrap_or_else(|_| "127.0.0.1:8100".into())
        .parse()
        .context("AEGIS_RAFT_BIND must be host:port")?;
    let advertise = std::env::var("AEGIS_RAFT_ADVERTISE").unwrap_or_else(|_| bind.to_string());
    let peers_raw = std::env::var("AEGIS_RAFT_PEERS").unwrap_or_default();
    let data_dir = std::env::var("AEGIS_RAFT_DATA_DIR")
        .unwrap_or_else(|_| format!("data/raft/node-{node_id}"));

    let peers = parse_peers(&peers_raw, node_id, &advertise)?;

    let mut config = NodeConfig::new(node_id, advertise.clone(), peers, &data_dir);
    config.test_hooks = env_bool("AEGIS_RAFT_TEST_HOOKS", false);
    let test_hooks = config.test_hooks;

    if config.peers.is_empty() {
        bail!("raft cluster must contain at least this node");
    }

    let node = Arc::new(
        RaftNode::start(config)
            .await
            .with_context(|| format!("starting raft node {node_id}"))?,
    );

    let app = router(Arc::clone(&node), test_hooks);
    let listener = TcpListener::bind(bind)
        .await
        .with_context(|| format!("binding {bind}"))?;
    tracing::info!(node_id, %bind, %advertise, "raft node listening");

    let verify_ms: u64 = std::env::var("AEGIS_RAFT_VERIFY_MS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1000);
    if verify_ms > 0 {
        node.spawn_divergence_monitor(std::time::Duration::from_millis(verify_ms));
    }

    // Bootstrap must run *after* the listener exists: `initialize` commits a
    // membership entry through the Raft protocol, so a 3-node cluster cannot
    // finish initialization until its peers can reach this node over HTTP.
    if env_bool("AEGIS_RAFT_BOOTSTRAP", false) {
        let bootstrap_node = Arc::clone(&node);
        tokio::spawn(async move {
            if let Err(e) = bootstrap_node.initialize().await {
                tracing::error!(node_id, error = %e, "bootstrap failed");
            } else {
                tracing::info!(node_id, "membership initialized");
            }
        });
    }

    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .context("serving HTTP")?;
    node.shutdown().await;
    Ok(())
}
