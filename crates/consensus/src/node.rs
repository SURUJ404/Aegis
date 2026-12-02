//! One Raft node: storage, transport, membership, writes, and divergence
//! verification.
//!
//! Writes are accepted only from the current leader. The sequences returned to
//! the caller are the ones assigned inside [`crate::store::Store`]'s
//! `RaftStateMachine::apply`, i.e. after quorum commit, never at proposal time.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use openraft::error::{ClientWriteError, RaftError};
use openraft::{BasicNode, Config, RaftMetrics, ServerState};
use serde::{Deserialize, Serialize};

use crate::network::Network;
use crate::store::Store;
use crate::types::{Command, CommandResult, NodeId, Raft};

/// Static per-process node configuration.
#[derive(Debug, Clone)]
pub struct NodeConfig {
    pub node_id: NodeId,
    /// Every node in the cluster, including this one, keyed by node id.
    pub peers: BTreeMap<NodeId, BasicNode>,
    /// The address other nodes and clients use to reach this node.
    pub advertise: String,
    pub data_dir: std::path::PathBuf,
    pub raft: Config,
    /// Enable `/test/*` routes that corrupt or inspect local state. Always
    /// false in the ordinary node binary; the multi-process tests set it.
    pub test_hooks: bool,
    /// How long a client write may wait for quorum before the API returns an
    /// `unavailable` result. The proposal may still commit later; clients must
    /// treat a timeout as "unknown" and reconcile (Stage 8 dedup does this).
    pub write_timeout: std::time::Duration,
    /// Run a cross-replica hash comparison every N committed commands (`0`
    /// disables the in-band check; the background monitor still runs).
    pub verify_every: u64,
}

impl NodeConfig {
    pub fn new(
        node_id: NodeId,
        advertise: impl Into<String>,
        peers: BTreeMap<NodeId, BasicNode>,
        data_dir: impl Into<std::path::PathBuf>,
    ) -> Self {
        let raft = Config {
            cluster_name: "aegis-stage7".into(),
            heartbeat_interval: 100,
            election_timeout_min: 300,
            election_timeout_max: 600,
            ..Default::default()
        };
        Self {
            node_id,
            peers,
            advertise: advertise.into(),
            data_dir: data_dir.into(),
            raft,
            test_hooks: false,
            write_timeout: std::time::Duration::from_secs(5),
            verify_every: 100,
        }
    }
}

/// Outcome of submitting a command to this node.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum WriteOutcome {
    /// The entry was committed by a quorum and applied; this is the
    /// deterministic state-machine result.
    Committed(CommandResult),
    /// This node is not the leader. The client must retry against the leader.
    NotLeader {
        leader_id: Option<NodeId>,
        leader_addr: Option<String>,
    },
    /// The local state hash disagrees with a peer at the same applied index.
    /// The node refuses further writes until an operator rebuilds it.
    Diverged { detail: String },
    /// The cluster has no elected leader or could not quorum the write.
    Unavailable { detail: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HashView {
    pub node_id: NodeId,
    pub last_applied: Option<u64>,
    pub state_hash: String,
    pub diverged: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeerHashCheck {
    pub node_id: NodeId,
    pub last_applied: Option<u64>,
    pub state_hash: Option<String>,
    pub compared: bool,
    pub matches: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyReport {
    pub local: HashView,
    pub peers: Vec<PeerHashCheck>,
    pub divergence: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeStatus {
    pub node_id: NodeId,
    pub advertise: String,
    pub state: String,
    pub term: u64,
    pub leader_id: Option<NodeId>,
    pub leader_addr: Option<String>,
    pub last_log_index: Option<u64>,
    pub last_applied: Option<u64>,
    pub last_applied_term: Option<u64>,
    pub state_hash: String,
    pub diverged: bool,
    pub peers: Vec<NodeId>,
}

pub struct RaftNode {
    pub id: NodeId,
    pub advertise: String,
    pub peers: BTreeMap<NodeId, BasicNode>,
    pub store: Arc<Store>,
    pub raft: Raft,
    diverged: Arc<AtomicBool>,
    write_timeout: std::time::Duration,
    verify_every: u64,
    writes_since_verify: std::sync::atomic::AtomicU64,
}

impl RaftNode {
    pub async fn start(config: NodeConfig) -> anyhow::Result<Self> {
        let store = Arc::new(Store::open(&config.data_dir)?);
        let raft_config = Arc::new(
            config
                .raft
                .validate()
                .map_err(|e| anyhow::anyhow!("invalid raft config: {e}"))?,
        );
        let raft = Raft::new(
            config.node_id,
            raft_config,
            Network,
            store.clone(),
            store.clone(),
        )
        .await
        .map_err(|e| anyhow::anyhow!("raft start: {e}"))?;

        Ok(Self {
            id: config.node_id,
            advertise: config.advertise,
            peers: config.peers,
            store,
            raft,
            diverged: Arc::new(AtomicBool::new(false)),
            write_timeout: config.write_timeout,
            verify_every: config.verify_every,
            writes_since_verify: std::sync::atomic::AtomicU64::new(0),
        })
    }

    /// Bootstrap the cluster membership. Safe to call on an already
    /// initialized node (it becomes a no-op) so restarts can call it
    /// unconditionally.
    pub async fn initialize(&self) -> anyhow::Result<()> {
        if self.raft.is_initialized().await.unwrap_or(false) {
            return Ok(());
        }
        match self.raft.initialize(self.peers.clone()).await {
            Ok(()) => Ok(()),
            Err(RaftError::APIError(openraft::error::InitializeError::NotAllowed(_))) => Ok(()),
            Err(e) => Err(anyhow::anyhow!("initialize: {e}")),
        }
    }

    pub fn is_diverged(&self) -> bool {
        self.diverged.load(Ordering::SeqCst)
    }

    pub fn local_hash(&self) -> HashView {
        HashView {
            node_id: self.id,
            last_applied: self.store.last_applied_index(),
            state_hash: self.store.state_hash(),
            diverged: self.is_diverged(),
        }
    }

    pub fn metrics(&self) -> RaftMetrics<NodeId, BasicNode> {
        self.raft.metrics().borrow().clone()
    }

    pub fn status(&self) -> NodeStatus {
        let m = self.metrics();
        let leader_addr = m
            .current_leader
            .and_then(|id| self.peers.get(&id).map(|n| n.addr.clone()));
        NodeStatus {
            node_id: self.id,
            advertise: self.advertise.clone(),
            state: format!("{:?}", m.state),
            term: m.current_term,
            leader_id: m.current_leader,
            leader_addr,
            last_log_index: m.last_log_index,
            last_applied: m.last_applied.as_ref().map(|l| l.index),
            last_applied_term: m.last_applied.as_ref().map(|l| l.leader_id.term),
            state_hash: self.store.state_hash(),
            diverged: self.is_diverged(),
            peers: self.peers.keys().copied().collect(),
        }
    }

    /// Submit a command. Only the leader can commit; a follower returns
    /// `NotLeader` with the current leader's address (if known).
    pub async fn write(&self, command: Command) -> WriteOutcome {
        if self.is_diverged() {
            return WriteOutcome::Diverged {
                detail: "local state hash diverged from a peer".into(),
            };
        }

        let metrics = self.metrics();
        if metrics.current_leader != Some(self.id) {
            return WriteOutcome::NotLeader {
                leader_id: metrics.current_leader,
                leader_addr: metrics
                    .current_leader
                    .and_then(|id| self.peers.get(&id).map(|n| n.addr.clone())),
            };
        }
        if metrics.state != ServerState::Leader {
            return WriteOutcome::Unavailable {
                detail: format!("node is {:?}, not an established leader", metrics.state),
            };
        }

        match tokio::time::timeout(self.write_timeout, self.raft.client_write(command)).await {
            Ok(Ok(resp)) => {
                let result = resp.data;
                let n = self.writes_since_verify.fetch_add(1, Ordering::SeqCst) + 1;
                if self.verify_every > 0 && n.is_multiple_of(self.verify_every) {
                    // In-band comparison every N committed commands. A peer at
                    // a different applied index is lag, not divergence, and is
                    // skipped by `verify_hashes`.
                    let report = self.verify_hashes().await;
                    if report.divergence {
                        tracing::error!(
                            node_id = self.id,
                            "hash divergence after {n} writes; node is fail-closed"
                        );
                    }
                }
                WriteOutcome::Committed(result)
            }
            Ok(Err(RaftError::APIError(ClientWriteError::ForwardToLeader(forward)))) => {
                let leader_id = forward.leader_id;
                let leader_addr = forward
                    .leader_node
                    .as_ref()
                    .map(|n| n.addr.clone())
                    .or_else(|| {
                        leader_id.and_then(|id| self.peers.get(&id).map(|n| n.addr.clone()))
                    });
                WriteOutcome::NotLeader {
                    leader_id,
                    leader_addr,
                }
            }
            Ok(Err(e)) => WriteOutcome::Unavailable {
                detail: e.to_string(),
            },
            Err(_) => WriteOutcome::Unavailable {
                detail: format!(
                    "commit not confirmed within {:?}; outcome is unknown",
                    self.write_timeout
                ),
            },
        }
    }

    /// Compare this node's canonical state hash with every reachable peer.
    ///
    /// Only peers at the *same* applied index are comparable. A mismatch sets
    /// the fail-closed divergence flag, after which [`Self::write`] refuses all
    /// commands. Different indices are normal replication lag, not divergence.
    pub async fn verify_hashes(&self) -> VerifyReport {
        let local = self.local_hash();
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(2))
            .build();

        let mut checks = Vec::new();
        let mut divergence = false;
        if let Ok(client) = client {
            for (id, node) in &self.peers {
                if *id == self.id {
                    continue;
                }
                let url = format!("http://{}/v1/hash", node.addr);
                match client.get(&url).send().await {
                    Ok(resp) => match resp.json::<HashView>().await {
                        Ok(peer) => {
                            let comparable = peer.last_applied.is_some()
                                && peer.last_applied == local.last_applied;
                            let matches = !comparable || peer.state_hash == local.state_hash;
                            if comparable && !matches {
                                divergence = true;
                            }
                            checks.push(PeerHashCheck {
                                node_id: *id,
                                last_applied: peer.last_applied,
                                state_hash: Some(peer.state_hash),
                                compared: comparable,
                                matches,
                                error: None,
                            });
                        }
                        Err(e) => checks.push(PeerHashCheck {
                            node_id: *id,
                            last_applied: None,
                            state_hash: None,
                            compared: false,
                            matches: true,
                            error: Some(format!("decode /v1/hash: {e}")),
                        }),
                    },
                    Err(e) => checks.push(PeerHashCheck {
                        node_id: *id,
                        last_applied: None,
                        state_hash: None,
                        compared: false,
                        matches: true,
                        error: Some(format!("unreachable: {e}")),
                    }),
                }
            }
        }

        if divergence {
            self.diverged.store(true, Ordering::SeqCst);
        }
        VerifyReport {
            local: self.local_hash(),
            peers: checks,
            divergence,
        }
    }

    /// Run [`Self::verify_hashes`] forever at a fixed interval. Unreachable
    /// peers are tolerated; only an actual same-index hash mismatch latches the
    /// divergence flag.
    pub fn spawn_divergence_monitor(self: &Arc<Self>, every: std::time::Duration) {
        let node = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(every);
            loop {
                ticker.tick().await;
                let report = node.verify_hashes().await;
                if report.divergence {
                    tracing::error!(
                        node_id = node.id,
                        "state hash divergence detected; node is fail-closed"
                    );
                }
            }
        });
    }

    pub async fn shutdown(&self) {
        let _ = self.raft.shutdown().await;
    }

    pub fn set_diverged_for_test(&self, value: bool) {
        self.diverged.store(value, Ordering::SeqCst);
    }

    pub fn inject_divergence_for_test(&self, market: lq_sequencer::MarketId) -> Result<(), String> {
        self.store.inject_divergence(market)
    }
}
