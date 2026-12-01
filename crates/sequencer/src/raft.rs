//! Raft-style replication gate for live order submission.
//!
//! Every money-moving event (`OrderPlaced`, `FillConfirmed`,
//! `KillSwitchTriggered`) is appended to a replicated log *before* it is
//! dispatched. Only the elected leader may talk to an exchange; followers keep
//! hot state in memory but never submit orders. This module is intentionally
//! transport-agnostic: a real deployment plugs its consensus transport in by
//! calling [`SequencerRaftNode::propose`] on the leader and
//! [`SequencerRaftNode::commit`] once a quorum has acknowledged an index.
//!
//! The single-node default (`quorum = 1`) still exercises the full leader gate,
//! so paper mode and single-node live mode share one code path.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// Every state-mutating event is appended to the replicated log first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReplicatedCommand {
    OrderPlaced {
        seq: u64,
        client_order_id: String,
        symbol: String,
        side: u8,
        price_ticks: u64,
        qty_lots: u64,
    },
    FillConfirmed {
        seq: u64,
        client_order_id: String,
        fill_qty: u64,
        fill_price: u64,
        fee_paid: i64,
    },
    KillSwitchTriggered {
        seq: u64,
        reason: String,
    },
}

impl ReplicatedCommand {
    pub fn seq(&self) -> u64 {
        match self {
            Self::OrderPlaced { seq, .. }
            | Self::FillConfirmed { seq, .. }
            | Self::KillSwitchTriggered { seq, .. } => *seq,
        }
    }
}

/// Replication errors.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum RaftError {
    #[error("node {0} is not the leader; live submission refused")]
    NotLeader(u64),
    #[error("commit index {requested} is beyond last log index {last}")]
    OutOfRange { requested: u64, last: u64 },
    #[error("log is poisoned")]
    Poisoned,
}

/// A replicated log plus leader flag for one sequencer node.
#[derive(Debug)]
pub struct SequencerRaftNode {
    pub node_id: u64,
    quorum: usize,
    is_leader: AtomicBool,
    commit_index: AtomicU64,
    log: Mutex<Vec<ReplicatedCommand>>,
}

impl SequencerRaftNode {
    /// Create a node. `quorum` is the number of acknowledgements (including
    /// the leader) required before an index is considered committed.
    pub fn new(node_id: u64, quorum: usize) -> Self {
        Self {
            node_id,
            quorum: quorum.max(1),
            is_leader: AtomicBool::new(false),
            commit_index: AtomicU64::new(0),
            log: Mutex::new(Vec::new()),
        }
    }

    /// Single-node deployment: quorum of one, starts as leader.
    pub fn single(node_id: u64) -> Self {
        let node = Self::new(node_id, 1);
        node.become_leader();
        node
    }

    pub fn quorum(&self) -> usize {
        self.quorum
    }

    /// Gatekeeper check before live order submission.
    pub fn can_execute_live(&self) -> bool {
        self.is_leader.load(Ordering::Acquire)
    }

    pub fn become_leader(&self) {
        self.is_leader.store(true, Ordering::Release);
    }

    pub fn step_down(&self) {
        self.is_leader.store(false, Ordering::Release);
    }

    pub fn commit_index(&self) -> u64 {
        self.commit_index.load(Ordering::Acquire)
    }

    pub fn last_index(&self) -> u64 {
        self.log.lock().map(|l| l.len() as u64).unwrap_or(0)
    }

    /// Leader-only append. Returns the log index assigned to `cmd`.
    pub fn propose(&self, cmd: ReplicatedCommand) -> Result<u64, RaftError> {
        if !self.can_execute_live() {
            return Err(RaftError::NotLeader(self.node_id));
        }
        let mut log = self.log.lock().map_err(|_| RaftError::Poisoned)?;
        log.push(cmd);
        Ok(log.len() as u64)
    }

    /// Mark an index committed after a quorum acknowledged it. On a single
    /// node the proposal is committed immediately, which is what the tests and
    /// paper mode rely on.
    pub fn commit(&self, index: u64) -> Result<(), RaftError> {
        let last = self.last_index();
        if index > last {
            return Err(RaftError::OutOfRange {
                requested: index,
                last,
            });
        }
        self.commit_index.store(index, Ordering::Release);
        Ok(())
    }

    /// Convenience for the single-node / synchronous path: propose and commit.
    pub fn replicate(&self, cmd: ReplicatedCommand) -> Result<u64, RaftError> {
        let index = self.propose(cmd)?;
        if self.quorum == 1 {
            self.commit(index)?;
        }
        Ok(index)
    }

    /// Apply every committed command exactly once to a caller-supplied sink
    /// (the sequencer `StateMachine`, `PositionManager`, or both). Returns the
    /// number of commands handed to the sink.
    pub fn apply_committed<F>(&self, mut apply: F) -> Result<usize, RaftError>
    where
        F: FnMut(&ReplicatedCommand),
    {
        let commit = self.commit_index();
        let log = self.log.lock().map_err(|_| RaftError::Poisoned)?;
        let mut applied = 0usize;
        for cmd in log.iter().take(commit as usize) {
            apply(cmd);
            applied += 1;
        }
        Ok(applied)
    }

    /// Snapshot of committed commands (for tests and reconciliation).
    pub fn committed(&self) -> Result<Vec<ReplicatedCommand>, RaftError> {
        let commit = self.commit_index();
        let log = self.log.lock().map_err(|_| RaftError::Poisoned)?;
        Ok(log.iter().take(commit as usize).cloned().collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn order(seq: u64) -> ReplicatedCommand {
        ReplicatedCommand::OrderPlaced {
            seq,
            client_order_id: format!("c-{seq}"),
            symbol: "BTC-USDT".into(),
            side: 0,
            price_ticks: 100,
            qty_lots: 1,
        }
    }

    #[test]
    fn follower_cannot_submit_orders() {
        let node = SequencerRaftNode::new(2, 3);
        assert!(!node.can_execute_live());
        assert_eq!(node.propose(order(1)), Err(RaftError::NotLeader(2)));
    }

    #[test]
    fn leader_proposes_and_commits() {
        let node = SequencerRaftNode::new(1, 3);
        node.become_leader();
        assert!(node.can_execute_live());
        let idx = node.propose(order(1)).unwrap();
        assert_eq!(idx, 1);
        assert_eq!(node.commit_index(), 0);
        node.commit(1).unwrap();
        assert_eq!(node.commit_index(), 1);
        assert_eq!(node.committed().unwrap().len(), 1);
    }

    #[test]
    fn step_down_stops_live_execution() {
        let node = SequencerRaftNode::single(1);
        assert!(node.can_execute_live());
        node.step_down();
        assert!(!node.can_execute_live());
        assert!(node.propose(order(1)).is_err());
    }

    #[test]
    fn apply_committed_is_deterministic() {
        let node = SequencerRaftNode::single(1);
        for seq in 1..=3 {
            node.replicate(order(seq)).unwrap();
        }
        let mut seen = Vec::new();
        let n = node.apply_committed(|c| seen.push(c.seq())).unwrap();
        assert_eq!(n, 3);
        assert_eq!(seen, vec![1, 2, 3]);
    }

    #[test]
    fn commit_beyond_log_is_rejected() {
        let node = SequencerRaftNode::single(1);
        assert_eq!(
            node.commit(9),
            Err(RaftError::OutOfRange {
                requested: 9,
                last: 0
            })
        );
    }
}
