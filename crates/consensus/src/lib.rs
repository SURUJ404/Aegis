//! Multi-node Raft replication for the deterministic money state machine.
//!
//! This crate wraps [`lq_perps::PerpsState`] in an openraft cluster. Only the
//! active leader accepts client writes, and sequences are assigned inside the
//! replicated state machine when a *committed* log entry is applied. That
//! ordering is what prevents a failed leader proposal from leaving a sequence
//! gap, and it keeps the money state machine a pure deterministic function of
//! the committed log.
//!
//! Stage 7 scope is paper-only: there is no venue adapter, no live switch and
//! no production credential handling.

pub mod network;
pub mod node;
pub mod server;
pub mod store;
pub mod types;

pub use network::Network;
pub use node::{
    HashView, NodeConfig, NodeStatus, PeerHashCheck, RaftNode, VerifyReport, WriteOutcome,
};
pub use openraft::BasicNode;
pub use server::router;
pub use store::Store;
pub use types::{typ, Command, CommandResult, NodeId, Raft, TypeConfig};
