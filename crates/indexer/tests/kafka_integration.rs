//! Real-broker integration tests. They are skipped unless the corresponding
//! environment variables point at a live service, so the normal workspace test
//! run stays hermetic:
//!
//! ```sh
//! AEGIS_KAFKA_BROKERS=127.0.0.1:19092 cargo test -p lq-indexer --test kafka_integration
//! AEGIS_POSTGRES_URL=postgres://lq:change_me_in_production@127.0.0.1:5432/liquidity \
//!   cargo test -p lq-indexer --test kafka_integration
//! ```

use std::time::{Duration, Instant};

use lq_indexer::{
    decode_record, start_publisher, Checkpoint, CheckpointStore, KafkaConfig, KafkaConsumer,
    PostgresCheckpointStore, Projection,
};
use lq_sequencer::{
    EntryPayload, EventSink, IndexEventEnvelope, LogEntry, MarketId, MarketTickCmd,
};
use lq_types::{Exchange, Symbol};
use rust_decimal_macros::dec;
use uuid::Uuid;

fn envelope(seq: u64, price: rust_decimal::Decimal) -> IndexEventEnvelope {
    IndexEventEnvelope {
        version: lq_sequencer::INDEX_EVENT_VERSION,
        entry: LogEntry {
            global_seq: seq,
            market_seq: seq,
            market: MarketId::new(Exchange::Paper, "BTC-USDT".parse::<Symbol>().unwrap()),
            ts_ms: 1_000 + seq,
            payload: EntryPayload::MarketTick(MarketTickCmd {
                last: price,
                bid: Some(price),
                ask: Some(price),
            }),
        },
        orders: vec![],
        fills: vec![],
        positions: vec![],
        funding: vec![],
        transfers: vec![],
        liquidations: vec![],
        adl: vec![],
        margin_flags: vec![],
        oracle: vec![],
        rejections: vec![],
        state_hash: format!("hash-{seq}"),
    }
}

#[tokio::test]
async fn kafka_roundtrip_preserves_order() {
    let Some(mut config) = KafkaConfig::from_env() else {
        eprintln!("skipping kafka test: AEGIS_KAFKA_BROKERS not set");
        return;
    };
    config.topic = format!("aegis.test.{}", Uuid::new_v4().simple());
    config.partition = 0;

    let publisher = start_publisher(config.clone())
        .await
        .expect("start publisher");
    publisher.publish(envelope(1, dec!(100))).unwrap();
    publisher.publish(envelope(2, dec!(101))).unwrap();
    publisher.publish(envelope(3, dec!(102))).unwrap();

    let consumer = KafkaConsumer::connect(&config).await.expect("consumer");
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut seen: Vec<IndexEventEnvelope> = Vec::new();
    let mut offset = consumer.earliest_offset().await.unwrap_or(0);
    while Instant::now() < deadline && seen.len() < 3 {
        let records = consumer.fetch(offset, 500).await.expect("fetch");
        for record in records {
            offset = record.offset + 1;
            seen.push(decode_record(&record.record).expect("decode"));
        }
    }

    assert_eq!(seen.len(), 3, "expected all published records");
    assert_eq!(
        seen.iter().map(|e| e.global_seq()).collect::<Vec<_>>(),
        vec![1, 2, 3]
    );
    assert_eq!(seen[2].state_hash, "hash-3");
    assert!(publisher.published() >= 1);
}

#[tokio::test]
async fn postgres_checkpoint_roundtrip() {
    let Ok(url) = std::env::var("AEGIS_POSTGRES_URL") else {
        eprintln!("skipping postgres test: AEGIS_POSTGRES_URL not set");
        return;
    };
    let key = format!("test-{}", Uuid::new_v4().simple());
    let store = PostgresCheckpointStore::connect(&url, key)
        .await
        .expect("connect postgres");
    store.ensure_schema().await.expect("schema");

    let mut projection = Projection::new();
    projection.last_global_seq = 42;
    projection.state_hash = "deadbeef".into();
    let checkpoint = Checkpoint {
        next_offset: 7,
        projection,
    };
    store.save(&checkpoint).await.expect("save");

    let loaded = store.load().await.expect("load").expect("present");
    assert_eq!(loaded.next_offset, 7);
    assert_eq!(loaded.projection.last_global_seq, 42);
    assert_eq!(loaded.projection.state_hash, "deadbeef");
}
