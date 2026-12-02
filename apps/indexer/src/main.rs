//! Paper-only indexer process.
//!
//! Consumes committed [`lq_sequencer::IndexEventEnvelope`]s from Kafka/Redpanda,
//! checkpoints its projection and offsets, and serves read-only REST/WS APIs.
//! It is intentionally not on the trading money path.
//!
//! Environment:
//!
//! | Variable | Default | Meaning |
//! |---|---|---|
//! | `AEGIS_INDEXER_BIND` | `127.0.0.1:8091` | HTTP/WS listen address |
//! | `AEGIS_KAFKA_BROKERS` | required | comma-separated broker list |
//! | `AEGIS_KAFKA_TOPIC` | `aegis.events` | single partition event topic |
//! | `AEGIS_KAFKA_PARTITION` | `0` | partition to consume/produce |
//! | `AEGIS_POSTGRES_URL` | unset | checkpoint database; unset = in-memory |
//! | `AEGIS_INDEXER_CHECKPOINT_KEY` | `default` | checkpoint row key |
//! | `AEGIS_INDEXER_FROM` | `earliest` | first offset when no checkpoint exists |
//! | `AEGIS_INDEXER_POLL_MS` | `500` | max fetch wait |

use std::net::SocketAddr;
use std::sync::Arc;

use anyhow::Context;
use lq_indexer::{
    run_consumer, CheckpointStore, KafkaConfig, KafkaConsumer, MemoryCheckpointStore,
    PostgresCheckpointStore,
};

fn env_or(name: &str, default: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| default.to_owned())
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let _ = dotenvy::dotenv();
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let bind: SocketAddr = env_or("AEGIS_INDEXER_BIND", "127.0.0.1:8091")
        .parse()
        .context("AEGIS_INDEXER_BIND must be host:port")?;
    let kafka = KafkaConfig::from_env()
        .context("AEGIS_KAFKA_BROKERS is required (comma-separated broker addresses)")?;
    let poll_ms = env_or("AEGIS_INDEXER_POLL_MS", "500")
        .parse::<i32>()
        .unwrap_or(500);
    let key = env_or("AEGIS_INDEXER_CHECKPOINT_KEY", "default");

    let store: Arc<dyn CheckpointStore> = match std::env::var("AEGIS_POSTGRES_URL") {
        Ok(url) if !url.trim().is_empty() => {
            let store = PostgresCheckpointStore::connect(&url, key)
                .await
                .context("connect checkpoint database")?;
            store.ensure_schema().await?;
            tracing::info!("using postgres checkpoint store");
            Arc::new(store)
        }
        _ => {
            tracing::warn!(
                "AEGIS_POSTGRES_URL not set; checkpoints are in-memory and lost on restart"
            );
            Arc::new(MemoryCheckpointStore::new())
        }
    };

    let indexer = lq_indexer::Indexer::open(store).await?;
    let consumer = KafkaConsumer::connect(&kafka)
        .await
        .context("connect kafka consumer")?;

    // Bootstrap the first offset when the checkpoint is fresh.
    let start = env_or("AEGIS_INDEXER_FROM", "earliest").to_ascii_lowercase();
    if indexer
        .metrics()
        .next_offset
        .load(std::sync::atomic::Ordering::Relaxed)
        == 0
    {
        let offset = if start == "latest" {
            consumer.high_watermark().await.unwrap_or(0)
        } else {
            consumer.earliest_offset().await.unwrap_or(0)
        };
        indexer.bootstrap_offset(offset).await?;
        tracing::info!(offset, from = %start, "bootstrapped indexer offset");
    }

    let (shutdown_tx, shutdown_rx) = tokio::sync::watch::channel(false);
    let consumer_task = {
        let indexer = Arc::clone(&indexer);
        tokio::spawn(async move {
            if let Err(err) = run_consumer(indexer, consumer, poll_ms, shutdown_rx).await {
                tracing::error!(%err, "indexer consumer stopped");
            }
        })
    };

    let router = lq_indexer::router(Arc::clone(&indexer));
    let listener = tokio::net::TcpListener::bind(bind).await?;
    tracing::info!(%bind, topic = %kafka.topic, "paper-only indexer listening");

    axum::serve(listener, router)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            let _ = shutdown_tx.send(true);
        })
        .await?;
    consumer_task.abort();
    Ok(())
}
