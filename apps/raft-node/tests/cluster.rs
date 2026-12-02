//! End-to-end multi-process test: three separate `raft-node` binaries, real
//! TCP, real durable directories, quorum commit, follower replication and
//! leader failover.

use std::net::SocketAddr;
use std::process::{Child, Command as ProcessCommand, Stdio};
use std::time::Duration;

use lq_consensus::Command;
use lq_sequencer::EntryPayload;
use lq_types::{Exchange, Symbol};
use rust_decimal::Decimal;
use tempfile::TempDir;

struct ProcNode {
    id: u64,
    addr: SocketAddr,
    dir: std::path::PathBuf,
    child: Child,
}

fn free_addr() -> SocketAddr {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.local_addr().unwrap()
}

fn transfer(amount: i64) -> Command {
    Command {
        market: lq_sequencer::MarketId::new(
            Exchange::Binance,
            "BTC-USDT".parse::<Symbol>().unwrap(),
        ),
        ts_ms: amount.unsigned_abs(),
        payload: EntryPayload::Transfer {
            subaccount: 0,
            amount: Decimal::from(amount),
        },
    }
}

fn spawn(
    id: u64,
    addr: SocketAddr,
    peers: &str,
    dir: &std::path::Path,
    bootstrap: bool,
) -> ProcNode {
    let exe = env!("CARGO_BIN_EXE_raft-node");
    let child = ProcessCommand::new(exe)
        .env("AEGIS_RAFT_NODE_ID", id.to_string())
        .env("AEGIS_RAFT_BIND", addr.to_string())
        .env("AEGIS_RAFT_ADVERTISE", addr.to_string())
        .env("AEGIS_RAFT_PEERS", peers)
        .env("AEGIS_RAFT_DATA_DIR", dir)
        .env(
            "AEGIS_RAFT_BOOTSTRAP",
            if bootstrap { "true" } else { "false" },
        )
        .env("AEGIS_RAFT_VERIFY_MS", "0")
        .env("AEGIS_RAFT_TEST_HOOKS", "true")
        .env("RUST_LOG", "warn")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn raft-node");
    ProcNode {
        id,
        addr,
        dir: dir.to_path_buf(),
        child,
    }
}

async fn wait_health(client: &reqwest::Client, addr: SocketAddr) {
    let url = format!("http://{addr}/healthz");
    for _ in 0..200 {
        if let Ok(resp) = client.get(&url).send().await {
            if resp.status().is_success() {
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("node at {addr} never became healthy");
}

async fn status(client: &reqwest::Client, addr: SocketAddr) -> serde_json::Value {
    client
        .get(format!("http://{addr}/v1/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn hash(client: &reqwest::Client, addr: SocketAddr) -> serde_json::Value {
    client
        .get(format!("http://{addr}/v1/hash"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn wait_leader(client: &reqwest::Client, addrs: &[SocketAddr]) -> (usize, serde_json::Value) {
    for _ in 0..400 {
        for (i, addr) in addrs.iter().enumerate() {
            let s = status(client, *addr).await;
            if s["state"] == "Leader"
                && s["leader_id"].as_u64() == Some(s["node_id"].as_u64().unwrap())
            {
                return (i, s);
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("no leader elected among {addrs:?}");
}

async fn write(
    client: &reqwest::Client,
    addr: SocketAddr,
    cmd: &Command,
) -> (reqwest::StatusCode, serde_json::Value) {
    let resp = client
        .post(format!("http://{addr}/v1/write"))
        .json(cmd)
        .send()
        .await
        .unwrap();
    let code = resp.status();
    let body = resp.json().await.unwrap();
    (code, body)
}

async fn wait_equal_hashes(client: &reqwest::Client, addrs: &[SocketAddr], min_index: u64) {
    for _ in 0..400 {
        let mut hashes = Vec::new();
        for addr in addrs {
            let h = hash(client, *addr).await;
            hashes.push(h);
        }
        let indices: Vec<Option<u64>> = hashes.iter().map(|h| h["last_applied"].as_u64()).collect();
        let all_applied = indices
            .iter()
            .all(|i| *i == indices[0] && i.unwrap_or(0) >= min_index);
        let same_hash = hashes
            .iter()
            .all(|h| h["state_hash"] == hashes[0]["state_hash"]);
        if all_applied && same_hash {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let mut last = Vec::new();
    for addr in addrs {
        last.push(hash(client, *addr).await);
    }
    panic!("hashes did not converge at applied index >= {min_index}: {last:?}");
}

fn stop(node: &mut ProcNode) {
    let _ = node.child.kill();
    let _ = node.child.wait();
}

impl Drop for ProcNode {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn three_processes_commit_replicate_and_fail_over() {
    let tmp = TempDir::new().unwrap();
    let addrs: Vec<SocketAddr> = (0..3).map(|_| free_addr()).collect();
    let peers = addrs
        .iter()
        .enumerate()
        .map(|(i, a)| format!("{}@{}", i + 1, a))
        .collect::<Vec<_>>()
        .join(",");

    let mut nodes: Vec<ProcNode> = (0..3)
        .map(|i| {
            let id = i as u64 + 1;
            let dir = tmp.path().join(format!("node-{id}"));
            spawn(id, addrs[i], &peers, &dir, id == 1)
        })
        .collect();

    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .unwrap();

    for addr in &addrs {
        wait_health(&client, *addr).await;
    }
    // Bootstrap is idempotent; this also exercises the explicit init route.
    let _ = client
        .post(format!("http://{}/v1/init", addrs[0]))
        .send()
        .await;

    let (leader, leader_status) = wait_leader(&client, &addrs).await;
    let leader_addr = addrs[leader];

    let (code, body) = write(&client, leader_addr, &transfer(100)).await;
    assert_eq!(code, reqwest::StatusCode::OK, "write failed: {body}");
    assert_eq!(body["status"], "committed");
    assert_eq!(body["global_seq"], 1);
    assert_eq!(body["market_seq"], 1);
    assert_eq!(body["accepted"], true);

    wait_equal_hashes(&client, &addrs, 1).await;

    // A follower's write path is not the money path.
    let follower = (0..3).find(|&i| i != leader).unwrap();
    let (code, body) = write(&client, addrs[follower], &transfer(1)).await;
    assert_eq!(code, reqwest::StatusCode::CONFLICT, "follower: {body}");
    assert_eq!(body["status"], "not_leader");

    // Kill the leader; the remaining two must elect a new one and continue
    // from the recovered committed state.
    stop(&mut nodes[leader]);
    let survivors: Vec<SocketAddr> = (0..3).filter(|&i| i != leader).map(|i| addrs[i]).collect();
    let (new_idx, new_status) = wait_leader(&client, &survivors).await;
    assert_ne!(new_status["node_id"], leader_status["node_id"]);
    let new_leader_addr = survivors[new_idx];

    let mut committed = None;
    for _ in 0..40 {
        let (code, body) = write(&client, new_leader_addr, &transfer(70)).await;
        if code == reqwest::StatusCode::OK && body["status"] == "committed" {
            committed = Some(body);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let committed = committed.expect("new leader never committed");
    assert_eq!(committed["global_seq"], 2);

    wait_equal_hashes(&client, &survivors, 2).await;

    // Stop everything and start three fresh processes over the same durable
    // directories. They must recover committed state from disk and continue
    // from the next sequence without re-running history.
    for node in &mut nodes {
        if node.child.try_wait().unwrap().is_none() {
            stop(node);
        }
    }
    tokio::time::sleep(Duration::from_millis(300)).await;

    let dirs: Vec<std::path::PathBuf> = nodes.iter().map(|n| n.dir.clone()).collect();
    let ids: Vec<u64> = nodes.iter().map(|n| n.id).collect();
    let mut restarted: Vec<ProcNode> = (0..3)
        .map(|i| spawn(ids[i], nodes[i].addr, &peers, &dirs[i], false))
        .collect();
    for addr in &addrs {
        wait_health(&client, *addr).await;
    }
    let (recovered_leader, _) = wait_leader(&client, &addrs).await;
    wait_equal_hashes(&client, &addrs, 2).await;

    let mut committed = None;
    for _ in 0..40 {
        let (code, body) = write(&client, addrs[recovered_leader], &transfer(9)).await;
        if code == reqwest::StatusCode::OK && body["status"] == "committed" {
            committed = Some(body);
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let committed = committed.expect("restarted cluster never committed");
    assert_eq!(committed["global_seq"], 3);

    for node in &mut restarted {
        stop(node);
    }
}
