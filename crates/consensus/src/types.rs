//! Replicated application types for the Raft cluster.
//!
//! The replicated payload is a sequencer [`EntryPayload`] plus the market and
//! logical timestamp. Sequences are **not** assigned by clients: the state
//! machine assigns them only when openraft hands it a *committed* entry, so a
//! failed/overwritten leader proposal can never leave a sequence gap.

use lq_sequencer::{EntryPayload, MarketId};
use serde::{Deserialize, Serialize};
use std::io::Cursor;

/// A client command proposed to the Raft leader.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
    pub market: MarketId,
    /// Logical timestamp supplied by the caller; no wall clock in the state
    /// machine.
    pub ts_ms: u64,
    pub payload: EntryPayload,
}

/// Result returned for every committed application entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandResult {
    /// Global sequence assigned by the state machine (0 for blank/membership).
    pub global_seq: u64,
    /// Per-market sequence assigned by the state machine.
    pub market_seq: u64,
    /// Canonical state hash after applying the command.
    pub state_hash: String,
    /// False when the command was sequenced but rejected by the margin/CLOB
    /// state machine. Rejections are normal deterministic outcomes, not errors.
    pub accepted: bool,
    /// Human-readable rejection reason (`None` when accepted).
    pub rejection: Option<String>,
}

openraft::declare_raft_types!(
    /// Raft type configuration: u64 node ids, JSON application payloads and a
    /// `Cursor<Vec<u8>>` snapshot body.
    pub TypeConfig:
        D = Command,
        R = CommandResult,
        NodeId = u64,
        Node = openraft::BasicNode,
);

pub type NodeId = u64;
pub type Raft = openraft::Raft<TypeConfig>;

pub mod typ {
    use openraft::BasicNode;

    use super::{NodeId, TypeConfig};

    pub type RaftError<E = openraft::error::Infallible> = openraft::error::RaftError<NodeId, E>;
    pub type RPCError<E = openraft::error::Infallible> =
        openraft::error::RPCError<NodeId, BasicNode, RaftError<E>>;
    pub type ClientWriteError = openraft::error::ClientWriteError<NodeId, BasicNode>;
    pub type ForwardToLeader = openraft::error::ForwardToLeader<NodeId, BasicNode>;
    pub type InitializeError = openraft::error::InitializeError<NodeId, BasicNode>;
    pub type ClientWriteResponse = openraft::raft::ClientWriteResponse<TypeConfig>;
}
