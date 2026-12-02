//! Kafka consumer loop: fetch committed offsets, apply, checkpoint.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use crate::indexer::Indexer;
use crate::kafka::{decode_record, KafkaConsumer};

/// Consume until `shutdown` flips to `true`.
///
/// A projection gap/version mismatch is a hard failure: continuing would serve
/// an incomplete or divergent read model. Transient broker errors are retried
/// with backoff and surfaced through the indexer's error metric.
pub async fn run_consumer(
    indexer: Arc<Indexer>,
    consumer: KafkaConsumer,
    poll_ms: i32,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<()> {
    tracing::info!(
        topic = consumer.topic(),
        partition = consumer.partition(),
        next_offset = indexer.metrics().next_offset.load(Ordering::Relaxed),
        "indexer consumer started"
    );

    loop {
        if *shutdown.borrow() {
            tracing::info!("indexer consumer shutting down");
            return Ok(());
        }

        match consumer.high_watermark().await {
            Ok(latest) => indexer.observe_high_watermark(latest),
            Err(err) => {
                tracing::warn!(%err, "failed to read kafka high watermark");
            }
        }

        let offset = indexer.metrics().next_offset.load(Ordering::Relaxed);
        let records = match consumer.fetch(offset, poll_ms).await {
            Ok(records) => records,
            Err(err) => {
                indexer.metrics().errors.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(%err, offset, "kafka fetch failed; retrying");
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(500)) => {}
                    _ = shutdown.changed() => {
                        if *shutdown.borrow() {
                            return Ok(());
                        }
                    }
                }
                continue;
            }
        };

        for record in records {
            let envelope = match decode_record(&record.record) {
                Ok(envelope) => envelope,
                Err(err) => {
                    indexer.metrics().errors.fetch_add(1, Ordering::Relaxed);
                    tracing::error!(%err, offset = record.offset, "dropping malformed event record");
                    // Advance past a malformed record so one bad write cannot
                    // wedge the consumer forever. The gap check still protects
                    // the projection from missing a real event.
                    let _ = indexer.ingest_malformed(record.offset).await;
                    continue;
                }
            };
            if let Err(err) = indexer.ingest(&envelope, record.offset).await {
                tracing::error!(
                    %err,
                    offset = record.offset,
                    global_seq = envelope.global_seq(),
                    "indexer projection failed; failing closed"
                );
                return Err(err.into());
            }
        }
    }
}
