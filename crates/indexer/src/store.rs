//! Checkpoint persistence for the indexer.
//!
//! A checkpoint is `(next Kafka offset, full projection)`. Saving both together
//! means a restart resumes exactly where it stopped without re-reading history
//! and without serving a half-applied view. Two implementations are provided:
//! an in-memory store for unit/integration tests and Postgres for deployment.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use sqlx::postgres::PgPool;
use sqlx::Row;

use crate::projection::Projection;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Checkpoint {
    /// Offset of the next Kafka record to fetch.
    pub next_offset: i64,
    pub projection: Projection,
}

impl Checkpoint {
    pub fn fresh() -> Self {
        Self {
            next_offset: 0,
            projection: Projection::new(),
        }
    }
}

#[async_trait]
pub trait CheckpointStore: Send + Sync {
    async fn load(&self) -> anyhow::Result<Option<Checkpoint>>;
    async fn save(&self, checkpoint: &Checkpoint) -> anyhow::Result<()>;
}

/// Shared in-process store. Cloning shares the same cell, which lets a test
/// drop and recreate the indexer to simulate a restart.
#[derive(Clone, Default)]
pub struct MemoryCheckpointStore {
    inner: Arc<Mutex<Option<Checkpoint>>>,
}

impl MemoryCheckpointStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn snapshot(&self) -> Option<Checkpoint> {
        self.inner
            .lock()
            .expect("checkpoint mutex poisoned")
            .clone()
    }
}

#[async_trait]
impl CheckpointStore for MemoryCheckpointStore {
    async fn load(&self) -> anyhow::Result<Option<Checkpoint>> {
        Ok(self.snapshot())
    }

    async fn save(&self, checkpoint: &Checkpoint) -> anyhow::Result<()> {
        *self.inner.lock().expect("checkpoint mutex poisoned") = Some(checkpoint.clone());
        Ok(())
    }
}

/// Postgres-backed checkpoint store. The schema is created lazily so an empty
/// database is enough to start the indexer. Only one row per `key` is kept.
#[derive(Clone)]
pub struct PostgresCheckpointStore {
    pool: PgPool,
    key: String,
}

impl PostgresCheckpointStore {
    pub fn new(pool: PgPool, key: impl Into<String>) -> Self {
        Self {
            pool,
            key: key.into(),
        }
    }

    pub async fn connect(url: &str, key: impl Into<String>) -> anyhow::Result<Self> {
        let pool = PgPool::connect(url).await?;
        Ok(Self::new(pool, key))
    }

    pub async fn ensure_schema(&self) -> anyhow::Result<()> {
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS indexer_checkpoint (
                 id TEXT PRIMARY KEY,
                 next_offset BIGINT NOT NULL,
                 last_global_seq BIGINT NOT NULL,
                 state_hash TEXT NOT NULL,
                 projection JSONB NOT NULL,
                 updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
             )",
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

#[async_trait]
impl CheckpointStore for PostgresCheckpointStore {
    async fn load(&self) -> anyhow::Result<Option<Checkpoint>> {
        self.ensure_schema().await?;
        let row = sqlx::query(
            "SELECT next_offset, projection::text AS projection
             FROM indexer_checkpoint WHERE id = $1",
        )
        .bind(&self.key)
        .fetch_optional(&self.pool)
        .await?;
        let Some(row) = row else {
            return Ok(None);
        };
        let next_offset: i64 = row.try_get("next_offset")?;
        let text: String = row.try_get("projection")?;
        let projection: Projection = serde_json::from_str(&text)?;
        Ok(Some(Checkpoint {
            next_offset,
            projection,
        }))
    }

    async fn save(&self, checkpoint: &Checkpoint) -> anyhow::Result<()> {
        self.ensure_schema().await?;
        let projection = serde_json::to_string(&checkpoint.projection)?;
        sqlx::query(
            "INSERT INTO indexer_checkpoint
                 (id, next_offset, last_global_seq, state_hash, projection, updated_at)
             VALUES ($1, $2, $3, $4, $5::jsonb, now())
             ON CONFLICT (id) DO UPDATE SET
                 next_offset = EXCLUDED.next_offset,
                 last_global_seq = EXCLUDED.last_global_seq,
                 state_hash = EXCLUDED.state_hash,
                 projection = EXCLUDED.projection,
                 updated_at = now()",
        )
        .bind(&self.key)
        .bind(checkpoint.next_offset)
        .bind(checkpoint.projection.last_global_seq as i64)
        .bind(&checkpoint.projection.state_hash)
        .bind(projection)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}
