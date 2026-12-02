//! Kafka/Redpanda transport for [`IndexEventEnvelope`]s.
//!
//! Publishing is asynchronous: [`KafkaPublisher::publish`] only enqueues onto a
//! bounded channel, so a slow or unavailable broker can never block the
//! sequencer's WAL/apply path. The channel is drained by a background task that
//! writes one record per envelope, keyed by `global_seq`, to a single partition
//! to preserve total order.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use lq_sequencer::{EventSink, IndexEventEnvelope};
use rskafka::client::partition::{Compression, OffsetAt, PartitionClient, UnknownTopicHandling};
use rskafka::client::ClientBuilder;
use rskafka::record::{Record, RecordAndOffset};
use tokio::sync::mpsc;

use crate::error::IndexerError;

const MAX_FETCH_BYTES: i32 = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct KafkaConfig {
    pub brokers: Vec<String>,
    pub topic: String,
    pub partition: i32,
}

impl KafkaConfig {
    pub fn new(brokers: Vec<String>, topic: impl Into<String>, partition: i32) -> Self {
        Self {
            brokers,
            topic: topic.into(),
            partition,
        }
    }

    /// `AEGIS_KAFKA_BROKERS` (comma separated) + `AEGIS_KAFKA_TOPIC`
    /// (default `aegis.events`) + `AEGIS_KAFKA_PARTITION` (default 0).
    pub fn from_env() -> Option<Self> {
        let raw = std::env::var("AEGIS_KAFKA_BROKERS").ok()?;
        let brokers: Vec<String> = raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect();
        if brokers.is_empty() {
            return None;
        }
        Some(Self {
            brokers,
            topic: std::env::var("AEGIS_KAFKA_TOPIC").unwrap_or_else(|_| "aegis.events".into()),
            partition: std::env::var("AEGIS_KAFKA_PARTITION")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
        })
    }
}

/// Non-blocking producer handle. Cloneable through `Arc`.
pub struct KafkaPublisher {
    tx: mpsc::Sender<IndexEventEnvelope>,
    dropped: AtomicU64,
    published: AtomicU64,
}

impl KafkaPublisher {
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn published(&self) -> u64 {
        self.published.load(Ordering::Relaxed)
    }
}

impl EventSink for KafkaPublisher {
    fn publish(&self, envelope: IndexEventEnvelope) -> Result<(), String> {
        match self.tx.try_send(envelope) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                Err("kafka publisher queue full".to_string())
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
                Err("kafka publisher stopped".to_string())
            }
        }
    }
}

/// Connect, ensure the single-partition topic exists, and spawn the writer.
pub async fn start_publisher(cfg: KafkaConfig) -> anyhow::Result<Arc<KafkaPublisher>> {
    let client = ClientBuilder::new(cfg.brokers.clone()).build().await?;

    // Creating an existing topic is an error we can safely ignore; the
    // partition client below retries while the topic metadata propagates.
    let _ = client
        .controller_client()?
        .create_topic(cfg.topic.clone(), 1, 1, 5_000)
        .await;

    let partition = client
        .partition_client(
            cfg.topic.clone(),
            cfg.partition,
            UnknownTopicHandling::Retry,
        )
        .await?;

    let (tx, mut rx) = mpsc::channel::<IndexEventEnvelope>(8_192);
    let handle = Arc::new(KafkaPublisher {
        tx,
        dropped: AtomicU64::new(0),
        published: AtomicU64::new(0),
    });
    let task_handle = Arc::clone(&handle);
    tokio::spawn(async move {
        while let Some(envelope) = rx.recv().await {
            let seq = envelope.global_seq();
            let Ok(value) = serde_json::to_vec(&envelope) else {
                tracing::error!(global_seq = seq, "failed to serialize index event");
                continue;
            };
            let record = Record {
                key: Some(seq.to_be_bytes().to_vec()),
                value: Some(value),
                headers: BTreeMap::new(),
                timestamp: chrono::Utc::now(),
            };
            match partition
                .produce(vec![record], Compression::NoCompression)
                .await
            {
                Ok(_) => {
                    task_handle.published.fetch_add(1, Ordering::Relaxed);
                }
                Err(err) => {
                    tracing::error!(%err, global_seq = seq, "kafka produce failed");
                }
            }
        }
    });

    Ok(handle)
}

/// Single-partition reader.
pub struct KafkaConsumer {
    partition: PartitionClient,
    topic: String,
    partition_id: i32,
}

impl KafkaConsumer {
    pub async fn connect(cfg: &KafkaConfig) -> anyhow::Result<Self> {
        let client = ClientBuilder::new(cfg.brokers.clone()).build().await?;
        let partition = client
            .partition_client(
                cfg.topic.clone(),
                cfg.partition,
                UnknownTopicHandling::Retry,
            )
            .await?;
        Ok(Self {
            partition,
            topic: cfg.topic.clone(),
            partition_id: cfg.partition,
        })
    }

    pub async fn fetch(&self, offset: i64, wait_ms: i32) -> anyhow::Result<Vec<RecordAndOffset>> {
        let (records, _high) = self
            .partition
            .fetch_records(offset, 0..MAX_FETCH_BYTES, wait_ms)
            .await?;
        Ok(records)
    }

    pub async fn high_watermark(&self) -> anyhow::Result<i64> {
        Ok(self.partition.get_offset(OffsetAt::Latest).await?)
    }

    pub async fn earliest_offset(&self) -> anyhow::Result<i64> {
        Ok(self.partition.get_offset(OffsetAt::Earliest).await?)
    }

    pub fn topic(&self) -> &str {
        &self.topic
    }

    pub fn partition(&self) -> i32 {
        self.partition_id
    }
}

/// Decode one Kafka record into an envelope, rejecting malformed payloads.
pub fn decode_record(record: &Record) -> Result<IndexEventEnvelope, IndexerError> {
    let value = record
        .value
        .as_ref()
        .ok_or_else(|| IndexerError::Decode("record has no value".into()))?;
    serde_json::from_slice(value).map_err(|e| IndexerError::Decode(e.to_string()))
}

pub fn encode_envelope(envelope: &IndexEventEnvelope) -> Result<Vec<u8>, IndexerError> {
    serde_json::to_vec(envelope).map_err(|e| IndexerError::Decode(e.to_string()))
}
