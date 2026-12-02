//! Indexer runtime: checkpointed projection + metrics + change broadcast.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;

use lq_sequencer::IndexEventEnvelope;
use serde::{Deserialize, Serialize};
use tokio::sync::{broadcast, RwLock};

use crate::projection::{Projection, ProjectionCounts, ProjectionError};
use crate::store::{Checkpoint, CheckpointStore};

/// Observable counters for lag/error dashboards and `/metrics`.
#[derive(Debug, Default)]
pub struct IndexerMetrics {
    pub processed: AtomicU64,
    pub duplicates: AtomicU64,
    pub errors: AtomicU64,
    pub gaps: AtomicU64,
    pub last_offset: AtomicI64,
    pub next_offset: AtomicI64,
    pub high_watermark: AtomicI64,
}

impl IndexerMetrics {
    pub fn lag(&self) -> i64 {
        let latest = self.high_watermark.load(Ordering::Relaxed);
        let next = self.next_offset.load(Ordering::Relaxed);
        (latest - next).max(0)
    }

    pub fn render_prometheus(&self) -> String {
        format!(
            concat!(
                "# HELP aegis_indexer_processed_total Envelopes applied since start.\n",
                "# TYPE aegis_indexer_processed_total counter\n",
                "aegis_indexer_processed_total {}\n",
                "# HELP aegis_indexer_duplicate_total Duplicate envelopes ignored.\n",
                "# TYPE aegis_indexer_duplicate_total counter\n",
                "aegis_indexer_duplicate_total {}\n",
                "# HELP aegis_indexer_error_total Projection/store errors.\n",
                "# TYPE aegis_indexer_error_total counter\n",
                "aegis_indexer_error_total {}\n",
                "# HELP aegis_indexer_gap_total Sequence gaps detected.\n",
                "# TYPE aegis_indexer_gap_total counter\n",
                "aegis_indexer_gap_total {}\n",
                "# HELP aegis_indexer_lag_records Records between the committed offset and the broker high watermark.\n",
                "# TYPE aegis_indexer_lag_records gauge\n",
                "aegis_indexer_lag_records {}\n",
                "# HELP aegis_indexer_last_global_seq Last applied global sequence.\n",
                "# TYPE aegis_indexer_last_global_seq gauge\n",
                "aegis_indexer_last_global_seq {}\n"
            ),
            self.processed.load(Ordering::Relaxed),
            self.duplicates.load(Ordering::Relaxed),
            self.errors.load(Ordering::Relaxed),
            self.gaps.load(Ordering::Relaxed),
            self.lag(),
            self.last_offset.load(Ordering::Relaxed),
        )
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IndexerStatus {
    pub last_global_seq: u64,
    pub state_hash: String,
    pub next_offset: i64,
    pub high_watermark: i64,
    pub lag_records: i64,
    pub processed: u64,
    pub duplicates: u64,
    pub errors: u64,
    pub gaps: u64,
    pub counts: ProjectionCounts,
}

/// Checkpointed indexer. Cheap to clone via `Arc`.
pub struct Indexer {
    projection: RwLock<Projection>,
    store: Arc<dyn CheckpointStore>,
    metrics: IndexerMetrics,
    tx: broadcast::Sender<String>,
}

impl Indexer {
    /// Open an indexer, restoring projection and Kafka offset from `store`.
    pub async fn open(store: Arc<dyn CheckpointStore>) -> anyhow::Result<Arc<Self>> {
        let checkpoint = store.load().await?.unwrap_or_else(Checkpoint::fresh);
        let next_offset = checkpoint.next_offset;
        let metrics = IndexerMetrics::default();
        metrics.next_offset.store(next_offset, Ordering::Relaxed);
        metrics.last_offset.store(next_offset, Ordering::Relaxed);
        metrics.high_watermark.store(next_offset, Ordering::Relaxed);
        let (tx, _) = broadcast::channel(1024);
        Ok(Arc::new(Self {
            projection: RwLock::new(checkpoint.projection),
            store,
            metrics,
            tx,
        }))
    }

    pub fn metrics(&self) -> &IndexerMetrics {
        &self.metrics
    }

    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.tx.subscribe()
    }

    /// Apply one envelope read from Kafka at `offset`.
    ///
    /// Duplicates are skipped but the offset still advances (so a redelivered
    /// record is never re-fetched). Gaps/version errors are returned so the
    /// caller can stop and fail closed rather than serve a corrupt view.
    pub async fn ingest(
        &self,
        envelope: &IndexEventEnvelope,
        offset: i64,
    ) -> Result<bool, ProjectionError> {
        let (advanced, checkpoint) = {
            let mut projection = self.projection.write().await;
            let advanced = match projection.apply(envelope) {
                Ok(v) => v,
                Err(err) => {
                    self.metrics.errors.fetch_add(1, Ordering::Relaxed);
                    if matches!(
                        err,
                        ProjectionError::Gap { .. } | ProjectionError::MarketGap { .. }
                    ) {
                        self.metrics.gaps.fetch_add(1, Ordering::Relaxed);
                    }
                    return Err(err);
                }
            };
            let checkpoint = Checkpoint {
                next_offset: offset + 1,
                projection: projection.clone(),
            };
            (advanced, checkpoint)
        };

        self.metrics
            .next_offset
            .store(offset + 1, Ordering::Relaxed);
        self.metrics.last_offset.store(offset, Ordering::Relaxed);
        if advanced {
            self.metrics.processed.fetch_add(1, Ordering::Relaxed);
            let _ = self
                .tx
                .send(serde_json::to_string(envelope).unwrap_or_default());
        } else {
            self.metrics.duplicates.fetch_add(1, Ordering::Relaxed);
        }

        // Persist even for duplicates: the offset must move forward.
        if let Err(err) = self.store.save(&checkpoint).await {
            self.metrics.errors.fetch_add(1, Ordering::Relaxed);
            tracing::error!(%err, "failed to persist indexer checkpoint");
        }
        Ok(advanced)
    }

    /// Mark the broker's latest offset so lag can be computed.
    pub fn observe_high_watermark(&self, latest: i64) {
        self.metrics
            .high_watermark
            .store(latest.max(0), Ordering::Relaxed);
    }

    /// Advance past a record that could not be decoded. This never changes the
    /// projection; a subsequent envelope with the next `global_seq` will still
    /// expose any true gap via [`Indexer::ingest`].
    pub async fn ingest_malformed(&self, offset: i64) -> anyhow::Result<()> {
        let checkpoint = {
            let projection = self.projection.read().await;
            Checkpoint {
                next_offset: offset + 1,
                projection: projection.clone(),
            }
        };
        self.metrics
            .next_offset
            .store(offset + 1, Ordering::Relaxed);
        self.metrics.last_offset.store(offset, Ordering::Relaxed);
        self.store.save(&checkpoint).await
    }

    pub async fn projection(&self) -> Projection {
        self.projection.read().await.clone()
    }

    /// Set the initial Kafka offset on a fresh checkpoint.
    pub async fn bootstrap_offset(&self, offset: i64) -> anyhow::Result<()> {
        let checkpoint = {
            let projection = self.projection.read().await;
            Checkpoint {
                next_offset: offset,
                projection: projection.clone(),
            }
        };
        self.metrics.next_offset.store(offset, Ordering::Relaxed);
        self.metrics.last_offset.store(offset, Ordering::Relaxed);
        self.metrics.high_watermark.store(offset, Ordering::Relaxed);
        self.store.save(&checkpoint).await
    }

    pub async fn status(&self) -> IndexerStatus {
        let projection = self.projection.read().await;
        IndexerStatus {
            last_global_seq: projection.last_global_seq,
            state_hash: projection.state_hash.clone(),
            next_offset: self.metrics.next_offset.load(Ordering::Relaxed),
            high_watermark: self.metrics.high_watermark.load(Ordering::Relaxed),
            lag_records: self.metrics.lag(),
            processed: self.metrics.processed.load(Ordering::Relaxed),
            duplicates: self.metrics.duplicates.load(Ordering::Relaxed),
            errors: self.metrics.errors.load(Ordering::Relaxed),
            gaps: self.metrics.gaps.load(Ordering::Relaxed),
            counts: projection.counts(),
        }
    }
}
