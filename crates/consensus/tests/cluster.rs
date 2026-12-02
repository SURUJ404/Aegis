//! Multi-node cluster behavior for the Stage 7 Raft implementation.
//!
//! These tests run three real nodes, each with its own durable directory and
//! HTTP listener, and drive them through the same code path the process binary
//! uses. They cover quorum commits, follower replication, leader failover,
//! restart recovery and fail-closed hash divergence.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use lq_consensus::{router, BasicNode, Command, NodeConfig, RaftNode, WriteOutcome};
use lq_sequencer::{EntryPayload, MarketId};
use lq_types::{Exchange, Symbol};
use rust_decimal::Decimal;
use tempfile::TempDir;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;

fn market() -> MarketId {
    MarketId::new(Exchange::Binance, "BTC-USDT".parse::<Symbol>().unwrap())
}

fn transfer(amount: i64) -> Command {
    Command {
        market: market(),
        ts_ms: amount.unsigned_abs(),
        payload: EntryPayload::Transfer {
            subaccount: 0,
            amount: Decimal::from(amount),
        },
    }
}

struct TestNode {
    id: u64,
    addr: String,
    dir: PathBuf,
    node: Arc<RaftNode>,
    server: JoinHandle<()>,
    alive: bool,
}

struct Cluster {
    nodes: Vec<TestNode>,
    peers: BTreeMap<u64, BasicNode>,
    _tmp: TempDir,
}

async fn bind() -> (TcpListener, SocketAddr) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    (listener, addr)
}

impl Cluster {
    async fn start(n: usize) -> Self {
        let tmp = TempDir::new().unwrap();
        let mut listeners = Vec::new();
        let mut peers = BTreeMap::new();
        for i in 1..=n {
            let (listener, addr) = bind().await;
            peers.insert(
                i as u64,
                BasicNode {
                    addr: addr.to_string(),
                },
            );
            listeners.push((listener, addr));
        }

        let mut nodes = Vec::new();
        for (i, (listener, addr)) in listeners.into_iter().enumerate() {
            let id = (i + 1) as u64;
            let dir = tmp.path().join(format!("node-{id}"));
            let mut config = NodeConfig::new(id, addr.to_string(), peers.clone(), &dir);
            config.raft.heartbeat_interval = 50;
            config.raft.election_timeout_min = 150;
            config.raft.election_timeout_max = 300;
            config.test_hooks = true;
            config.write_timeout = Duration::from_millis(800);
            let node = Arc::new(RaftNode::start(config).await.unwrap());
            let app = router(Arc::clone(&node), true);
            let server = tokio::spawn(async move {
                let _ = axum::serve(listener, app).await;
            });
            nodes.push(TestNode {
                id,
                addr: addr.to_string(),
                dir,
                node,
                server,
                alive: true,
            });
        }

        Self {
            nodes,
            peers,
            _tmp: tmp,
        }
    }

    async fn initialize(&self) {
        self.nodes[0].node.initialize().await.unwrap();
    }

    fn live_ids(&self) -> Vec<usize> {
        self.nodes
            .iter()
            .enumerate()
            .filter(|(_, n)| n.alive)
            .map(|(i, _)| i)
            .collect()
    }

    async fn wait_leader(&self) -> usize {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while tokio::time::Instant::now() < deadline {
            for i in self.live_ids() {
                let s = self.nodes[i].node.status();
                if s.state == "Leader" && s.leader_id == Some(self.nodes[i].id) {
                    return i;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("no leader elected");
    }

    async fn wait_leader_among(&self, ids: &[usize]) -> usize {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        while tokio::time::Instant::now() < deadline {
            for &i in ids {
                let s = self.nodes[i].node.status();
                if s.state == "Leader" && s.leader_id == Some(self.nodes[i].id) {
                    return i;
                }
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("no leader elected among {ids:?}");
    }

    async fn write(&self, leader: usize, cmd: Command) -> WriteOutcome {
        tokio::time::timeout(Duration::from_secs(10), self.nodes[leader].node.write(cmd))
            .await
            .expect("write did not return within 10s")
    }

    async fn wait_applied(&self, index: u64) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while tokio::time::Instant::now() < deadline {
            let all = self
                .live_ids()
                .into_iter()
                .all(|i| self.nodes[i].node.store.last_applied_index() >= Some(index));
            if all {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("followers did not reach applied index {index}");
    }

    async fn wait_equal_hashes(&self) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while tokio::time::Instant::now() < deadline {
            let views: Vec<_> = self
                .live_ids()
                .into_iter()
                .map(|i| self.nodes[i].node.local_hash())
                .collect();
            let first = &views[0];
            if views
                .iter()
                .all(|v| v.last_applied == first.last_applied && v.state_hash == first.state_hash)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("state hashes did not converge");
    }

    async fn stop(&mut self, idx: usize) {
        let n = &mut self.nodes[idx];
        n.node.shutdown().await;
        n.server.abort();
        n.alive = false;
        tokio::time::sleep(Duration::from_millis(100)).await;
    }

    async fn restart(&mut self, idx: usize) {
        let id = self.nodes[idx].id;
        let dir = self.nodes[idx].dir.clone();
        let addr = self.nodes[idx].addr.clone();

        // Retry binding the previous address in case the OS still holds it.
        let mut listener = None;
        for _ in 0..50 {
            match TcpListener::bind(&addr).await {
                Ok(l) => {
                    listener = Some(l);
                    break;
                }
                Err(_) => tokio::time::sleep(Duration::from_millis(50)).await,
            }
        }
        let listener = listener.expect("rebind restarted node address");

        let mut config = NodeConfig::new(id, addr.clone(), self.peers.clone(), &dir);
        config.raft.heartbeat_interval = 50;
        config.raft.election_timeout_min = 150;
        config.raft.election_timeout_max = 300;
        config.test_hooks = true;
        config.write_timeout = Duration::from_millis(800);
        let node = Arc::new(RaftNode::start(config).await.unwrap());
        // Recovery is driven by the persisted log; initialize is a no-op on an
        // initialized node.
        node.initialize().await.unwrap();
        let app = router(Arc::clone(&node), true);
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        self.nodes[idx] = TestNode {
            id,
            addr,
            dir,
            node,
            server,
            alive: true,
        };
    }

    async fn shutdown(mut self) {
        for n in &mut self.nodes {
            if n.alive {
                n.node.shutdown().await;
                n.server.abort();
                n.alive = false;
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_node_cluster_commits_and_replicates() {
    let cluster = Cluster::start(3).await;
    cluster.initialize().await;
    let leader = cluster.wait_leader().await;

    let outcome = cluster.write(leader, transfer(100)).await;
    match outcome {
        WriteOutcome::Committed(result) => {
            assert_eq!(result.global_seq, 1);
            assert_eq!(result.market_seq, 1);
            assert!(result.accepted);
            assert!(!result.state_hash.is_empty());
        }
        other => panic!("expected committed, got {other:?}"),
    }

    cluster.wait_applied(2).await;
    cluster.wait_equal_hashes().await;

    let report = cluster.nodes[leader].node.verify_hashes().await;
    assert!(!report.divergence, "unexpected divergence: {report:?}");
    let compared = report.peers.iter().filter(|p| p.compared).count();
    assert!(compared >= 1, "expected at least one comparable peer");

    // A follower must not claim the write path.
    let follower = (0..3).find(|&i| i != leader).unwrap();
    match cluster.write(follower, transfer(1)).await {
        WriteOutcome::NotLeader { .. } => {}
        other => panic!("follower accepted a write: {other:?}"),
    }

    cluster.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lost_quorum_blocks_commits_until_a_peer_returns() {
    let mut cluster = Cluster::start(3).await;
    cluster.initialize().await;
    let leader = cluster.wait_leader().await;
    assert!(matches!(
        cluster.write(leader, transfer(10)).await,
        WriteOutcome::Committed(_)
    ));
    cluster.wait_applied(2).await;

    let followers: Vec<usize> = (0..3).filter(|&i| i != leader).collect();
    for &i in &followers {
        cluster.stop(i).await;
    }

    // With only one of three nodes alive there is no quorum. Either the write
    // returns an error or it never commits; both mean no sequence was burned.
    let before = cluster.nodes[leader].node.store.last_applied_index();
    let outcome = cluster.write(leader, transfer(999)).await;
    assert!(
        !matches!(&outcome, WriteOutcome::Committed(_)),
        "write committed without quorum: {outcome:?}"
    );
    assert_eq!(
        cluster.nodes[leader].node.store.last_applied_index(),
        before
    );

    // Restore quorum and confirm commits resume on the surviving leader.
    cluster.restart(followers[0]).await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    let mut committed = false;
    while tokio::time::Instant::now() < deadline {
        if let WriteOutcome::Committed(r) = cluster.write(leader, transfer(20)).await {
            assert!(
                r.global_seq >= 2,
                "sequence regressed after quorum was restored: {}",
                r.global_seq
            );
            committed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(committed, "commit did not resume after quorum returned");

    cluster.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn leader_failover_preserves_state_and_accepts_new_writes() {
    let mut cluster = Cluster::start(3).await;
    cluster.initialize().await;
    let leader = cluster.wait_leader().await;
    assert!(matches!(
        cluster.write(leader, transfer(50)).await,
        WriteOutcome::Committed(_)
    ));
    cluster.wait_applied(2).await;
    cluster.wait_equal_hashes().await;
    let hash_before = cluster.nodes[leader].node.local_hash().state_hash;

    cluster.stop(leader).await;
    let survivors: Vec<usize> = (0..3).filter(|&i| i != leader).collect();
    let new_leader = cluster.wait_leader_among(&survivors).await;

    // The new leader must have recovered the committed state before writing.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while cluster.nodes[new_leader].node.store.last_applied_index() < Some(1)
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(
        cluster.nodes[new_leader].node.local_hash().state_hash,
        hash_before
    );

    match cluster.write(new_leader, transfer(70)).await {
        WriteOutcome::Committed(r) => assert_eq!(r.global_seq, 2),
        other => panic!("new leader failed to commit: {other:?}"),
    }
    cluster.wait_equal_hashes().await;

    cluster.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn full_restart_recovers_from_persisted_log_and_state() {
    let mut cluster = Cluster::start(3).await;
    cluster.initialize().await;
    let leader = cluster.wait_leader().await;
    for amount in [11, 22, 33] {
        let outcome = cluster.write(leader, transfer(amount)).await;
        assert!(matches!(outcome, WriteOutcome::Committed(_)));
    }
    cluster.wait_applied(4).await;
    cluster.wait_equal_hashes().await;
    let hash = cluster.nodes[leader].node.local_hash().state_hash;
    let applied = cluster.nodes[leader].node.store.last_applied_index();

    for i in 0..3 {
        cluster.stop(i).await;
    }
    for i in 0..3 {
        cluster.restart(i).await;
    }

    // Every node must rejoin with the committed state, and the cluster must
    // elect a leader and continue from the next sequence.
    let new_leader = cluster.wait_leader().await;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    while cluster.nodes[new_leader].node.store.last_applied_index() < applied
        && tokio::time::Instant::now() < deadline
    {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(cluster.nodes[new_leader].node.local_hash().state_hash, hash);

    match cluster.write(new_leader, transfer(44)).await {
        WriteOutcome::Committed(r) => assert_eq!(r.global_seq, 4),
        other => panic!("restarted cluster failed to commit: {other:?}"),
    }
    cluster.wait_equal_hashes().await;

    cluster.shutdown().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn same_index_hash_mismatch_fails_closed() {
    let cluster = Cluster::start(3).await;
    cluster.initialize().await;
    let leader = cluster.wait_leader().await;
    assert!(matches!(
        cluster.write(leader, transfer(5)).await,
        WriteOutcome::Committed(_)
    ));
    cluster.wait_applied(2).await;
    cluster.wait_equal_hashes().await;

    // Corrupt one node's money state outside Raft. Its applied index stays the
    // same, so a hash comparison at equal index must detect the mismatch.
    let victim = (0..3).find(|&i| i != leader).unwrap();
    cluster.nodes[victim]
        .node
        .inject_divergence_for_test(market())
        .unwrap();
    assert_ne!(
        cluster.nodes[victim].node.local_hash().state_hash,
        cluster.nodes[leader].node.local_hash().state_hash
    );

    let report = cluster.nodes[victim].node.verify_hashes().await;
    assert!(report.divergence, "divergence not detected: {report:?}");
    assert!(cluster.nodes[victim].node.is_diverged());

    // Fail closed: the corrupted node refuses even though it is a follower.
    match cluster.write(victim, transfer(1)).await {
        WriteOutcome::Diverged { .. } => {}
        other => panic!("diverged node accepted a write: {other:?}"),
    }

    cluster.shutdown().await;
}
