//! Indexer error types.

#[derive(Debug, thiserror::Error)]
pub enum IndexerError {
    #[error("event decode: {0}")]
    Decode(String),
    #[error("projection: {0}")]
    Projection(#[from] crate::projection::ProjectionError),
    #[error("store: {0}")]
    Store(String),
    #[error("kafka: {0}")]
    Kafka(String),
}

impl From<sqlx::Error> for IndexerError {
    fn from(value: sqlx::Error) -> Self {
        Self::Store(value.to_string())
    }
}
