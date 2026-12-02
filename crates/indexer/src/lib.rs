//! `lq-indexer`: off-money-path event stream and read model.
//!
//! The trading engine writes the authoritative WAL and applies the deterministic
//! state machine. `lq-indexer` consumes the derived, ordered event stream
//! (Kafka/Redpanda), folds it into queryable orders/fills/positions/sequence
//! state, checkpoints `(Kafka offset, projection)` and serves REST + WebSocket
//! reads. Nothing here is imported by the state machine or the matching path.

pub mod error;
pub mod indexer;
pub mod kafka;
pub mod projection;
pub mod runner;
pub mod service;
pub mod store;

pub use error::IndexerError;
pub use indexer::{Indexer, IndexerMetrics, IndexerStatus};
pub use kafka::{
    decode_record, encode_envelope, start_publisher, KafkaConfig, KafkaConsumer, KafkaPublisher,
};
pub use projection::{
    market_key, position_key, MarketSequence, Projection, ProjectionCounts, ProjectionError,
};
pub use runner::run_consumer;
pub use service::router;
pub use store::{Checkpoint, CheckpointStore, MemoryCheckpointStore, PostgresCheckpointStore};
