//! Stage 6 indexer behaviour: ordering, idempotency, restart recovery, API
//! contracts and stream delivery. These tests use the real `PerpsState` state
//! machine to produce envelopes, so the read-model input is exactly what the
//! gateway publishes.

use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use lq_indexer::{Indexer, MemoryCheckpointStore, Projection, ProjectionError};
use lq_perps::PerpsState;
use lq_sequencer::{
    EntryPayload, IndexEventEnvelope, LogEntry, MarketId, MarketTickCmd, PlaceOrderCmd, Sequencer,
    SequencerConfig,
};
use lq_types::{Exchange, OrderType, Side, Symbol, TimeInForce};
use rust_decimal_macros::dec;
use tower::ServiceExt;
use uuid::Uuid;

fn market() -> MarketId {
    MarketId::new(Exchange::Paper, "BTC-USDT".parse::<Symbol>().unwrap())
}

fn sequencer() -> (Sequencer<PerpsState>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let seq = Sequencer::open(SequencerConfig::new(dir.path()), PerpsState::new()).unwrap();
    (seq, dir)
}

fn deposit(
    seq: &mut Sequencer<PerpsState>,
    subaccount: u64,
    amount: rust_decimal::Decimal,
) -> IndexEventEnvelope {
    let (entry, outputs) = seq
        .append_with_outputs(
            market(),
            Some(1),
            EntryPayload::Transfer { subaccount, amount },
        )
        .unwrap();
    seq.state().build_index_envelope(&entry, &outputs)
}

fn place(
    seq: &mut Sequencer<PerpsState>,
    order_id: Uuid,
    subaccount: u64,
    owner: &str,
    side: Side,
    price: rust_decimal::Decimal,
    ts_ms: u64,
) -> IndexEventEnvelope {
    let (entry, outputs) = seq
        .append_with_outputs(
            market(),
            Some(ts_ms),
            EntryPayload::PlaceOrder(PlaceOrderCmd {
                order_id,
                client_order_id: format!("c-{order_id}"),
                side,
                order_type: OrderType::Limit,
                price: Some(price),
                quantity: dec!(1),
                time_in_force: TimeInForce::Gtc,
                owner: owner.into(),
                subaccount: Some(subaccount),
                ..Default::default()
            }),
        )
        .unwrap();
    seq.state().build_index_envelope(&entry, &outputs)
}

fn tick(seq: &mut Sequencer<PerpsState>, price: rust_decimal::Decimal) -> IndexEventEnvelope {
    let (entry, outputs) = seq
        .append_with_outputs(
            market(),
            Some(10),
            EntryPayload::MarketTick(MarketTickCmd {
                last: price,
                bid: Some(price),
                ask: Some(price),
            }),
        )
        .unwrap();
    seq.state().build_index_envelope(&entry, &outputs)
}

#[test]
fn projection_applies_ordered_events_and_is_idempotent() {
    let (mut seq, _dir) = sequencer();
    let events = [
        deposit(&mut seq, 0, dec!(100000)),
        deposit(&mut seq, 1, dec!(100000)),
        place(
            &mut seq,
            Uuid::from_u128(1),
            0,
            "mm-0",
            Side::Bid,
            dec!(100),
            2,
        ),
        place(
            &mut seq,
            Uuid::from_u128(2),
            1,
            "mm-1",
            Side::Ask,
            dec!(100),
            2,
        ),
        tick(&mut seq, dec!(100)),
    ];

    let mut projection = Projection::new();
    for event in &events {
        assert!(projection.apply(event).unwrap());
    }
    assert_eq!(projection.last_global_seq, 5);
    assert_eq!(projection.fills.len(), 1);
    assert_eq!(projection.orders.len(), 2);
    assert_eq!(projection.positions.len(), 2);
    assert!(projection.validate().is_ok());

    // Duplicate delivery must not change the view.
    let before = projection.clone();
    assert!(!projection.apply(&events[3]).unwrap());
    assert_eq!(projection, before);
}

#[test]
fn gap_and_version_are_rejected() {
    let (mut seq, _dir) = sequencer();
    let e1 = deposit(&mut seq, 0, dec!(1000));
    let e2 = deposit(&mut seq, 1, dec!(1000));
    let mut projection = Projection::new();
    projection.apply(&e1).unwrap();

    // Skip e2: the next event is a gap.
    let mut skipped = e2.clone();
    skipped.entry.global_seq = 3;
    let err = projection.apply(&skipped).unwrap_err();
    assert_eq!(
        err,
        ProjectionError::Gap {
            expected: 2,
            got: 3
        }
    );

    let mut projection = Projection::new();
    let mut tampered = e1.clone();
    tampered.version = 999;
    assert!(matches!(
        projection.apply(&tampered),
        Err(ProjectionError::Version { .. })
    ));

    let mut projection = Projection::new();
    let mut gap = e1.clone();
    gap.entry.global_seq = 2;
    assert!(matches!(
        projection.apply(&gap),
        Err(ProjectionError::Gap {
            expected: 1,
            got: 2
        })
    ));
}

#[tokio::test]
async fn restart_restores_projection_and_offset() {
    let store = Arc::new(MemoryCheckpointStore::new());
    let (mut seq, _dir) = sequencer();
    let events = [
        deposit(&mut seq, 0, dec!(100000)),
        place(
            &mut seq,
            Uuid::from_u128(1),
            0,
            "mm-0",
            Side::Bid,
            dec!(99),
            2,
        ),
        tick(&mut seq, dec!(99)),
    ];

    {
        let indexer = Indexer::open(store.clone()).await.unwrap();
        for (offset, event) in events.iter().enumerate() {
            indexer.ingest(event, offset as i64).await.unwrap();
        }
        assert_eq!(indexer.status().await.last_global_seq, 3);
        assert_eq!(indexer.status().await.next_offset, 3);
    }

    // New process: same store.
    let restarted = Indexer::open(store).await.unwrap();
    let status = restarted.status().await;
    assert_eq!(status.last_global_seq, 3);
    assert_eq!(status.next_offset, 3);
    assert_eq!(status.counts.orders, 1);
    assert_eq!(
        restarted.projection().await.state_hash,
        events[2].state_hash
    );

    // Redelivery of the last event is ignored, not re-applied.
    assert!(!restarted.ingest(&events[2], 2).await.unwrap());
}

#[tokio::test]
async fn stream_subscribers_receive_committed_envelopes() {
    let store = Arc::new(MemoryCheckpointStore::new());
    let indexer = Indexer::open(store).await.unwrap();
    let mut rx = indexer.subscribe();
    let (mut seq, _dir) = sequencer();
    let event = deposit(&mut seq, 0, dec!(500));
    indexer.ingest(&event, 0).await.unwrap();
    let text = rx.recv().await.unwrap();
    let decoded: IndexEventEnvelope = serde_json::from_str(&text).unwrap();
    assert_eq!(decoded.global_seq(), 1);
}

#[tokio::test]
async fn rest_contracts_serve_orders_fills_positions_and_status() {
    let store = Arc::new(MemoryCheckpointStore::new());
    let indexer = Indexer::open(store).await.unwrap();
    let (mut seq, _dir) = sequencer();
    let events = [
        deposit(&mut seq, 0, dec!(100000)),
        deposit(&mut seq, 1, dec!(100000)),
        place(
            &mut seq,
            Uuid::from_u128(1),
            0,
            "mm-0",
            Side::Bid,
            dec!(100),
            2,
        ),
        place(
            &mut seq,
            Uuid::from_u128(2),
            1,
            "mm-1",
            Side::Ask,
            dec!(100),
            2,
        ),
    ];
    for (offset, event) in events.iter().enumerate() {
        indexer.ingest(event, offset as i64).await.unwrap();
    }
    let app = lq_indexer::router(indexer);

    let status = get_json(&app, "/v1/status").await;
    assert_eq!(status["last_global_seq"], 4);
    assert_eq!(status["counts"]["fills"], 1);
    assert_eq!(status["errors"], 0);

    let orders = get_json(&app, "/v1/orders").await;
    assert_eq!(orders["orders"].as_array().unwrap().len(), 2);

    let open = get_json(&app, "/v1/orders?subaccount=0").await;
    assert_eq!(open["orders"].as_array().unwrap().len(), 1);

    let fills = get_json(&app, "/v1/fills").await;
    assert_eq!(fills["fills"].as_array().unwrap().len(), 1);
    assert_eq!(fills["fills"][0]["quantity"], "1");

    let positions = get_json(&app, "/v1/positions?subaccount=0").await;
    let positions = positions["positions"].as_array().unwrap();
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0]["base_qty"], "1");

    let sequence = get_json(&app, "/v1/sequence").await;
    assert_eq!(sequence["last_global_seq"], 4);

    let metrics = get_text(&app, "/metrics").await;
    assert!(metrics.contains("aegis_indexer_processed_total"));

    let missing = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/v1/orders/{}", Uuid::from_u128(99)))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
}

async fn get_json(app: &axum::Router, uri: &str) -> serde_json::Value {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "uri {uri}");
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

async fn get_text(app: &axum::Router, uri: &str) -> String {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

/// Compile-time assertion that the envelope can round-trip through the wire
/// format the Kafka producer uses. (Kept here so a schema change cannot silently
/// break the transport.)
#[test]
fn envelope_wire_roundtrip() {
    let entry = LogEntry {
        global_seq: 7,
        market_seq: 3,
        market: market(),
        ts_ms: 99,
        payload: EntryPayload::MarketTick(MarketTickCmd {
            last: dec!(123.45),
            bid: Some(dec!(123.44)),
            ask: Some(dec!(123.46)),
        }),
    };
    let envelope = IndexEventEnvelope {
        version: lq_sequencer::INDEX_EVENT_VERSION,
        entry,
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
        state_hash: "abc".into(),
    };
    let bytes = lq_indexer::encode_envelope(&envelope).unwrap();
    let decoded: IndexEventEnvelope = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(decoded, envelope);
}
