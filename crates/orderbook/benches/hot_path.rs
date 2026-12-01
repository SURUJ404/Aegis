use criterion::{black_box, criterion_group, criterion_main, Criterion, Throughput};
use lq_orderbook::arena::{ArenaOrderBook, OrderArena, OrderNode, PriceLevelQueue, Side, NULL_IDX};

/// Single-order lifecycle: allocate a slot, enqueue at a price level, cancel it
/// from the level, and recycle the slot. This is the exact hot path the
/// zero-allocation invariant test guards.
fn bench_zero_alloc_order_lifecycle(c: &mut Criterion) {
    let mut group = c.benchmark_group("orderbook_hot_path");
    group.throughput(Throughput::Elements(1));

    let mut arena = OrderArena::with_capacity(65_536);
    let mut queue = PriceLevelQueue::new();
    let mut order_id = 1u64;

    group.bench_function("allocate_enqueue_cancel_free", |b| {
        b.iter(|| {
            order_id += 1;
            let idx = arena
                .allocate(black_box(OrderNode {
                    order_id,
                    price: 100_000,
                    qty: 5,
                    side: Side::Bid,
                    prev: NULL_IDX,
                    next: NULL_IDX,
                }))
                .unwrap();

            queue.push_back(&mut arena, idx);
            queue.unlink(&mut arena, idx);
            black_box(arena.free(idx));
        });
    });

    group.finish();
}

/// Order-level matching throughput: post a full depth ladder, then repeatedly
/// cross the touch so resting orders are consumed and the arena recycled.
fn bench_matching_throughput(c: &mut Criterion) {
    let mut group = c.benchmark_group("orderbook_matching");
    group.throughput(Throughput::Elements(1_000));

    group.bench_function("match_1000_orders", |b| {
        b.iter(|| {
            let mut book = ArenaOrderBook::with_capacity(4_096);
            // 500 asks above and 500 bids below the touch.
            for i in 0..500u64 {
                book.post(1 + i, Side::Ask, 10_001 + i, 10);
                book.post(1_000 + i, Side::Bid, 9_999 - i, 10);
            }
            // Two aggressive sweepers consume both sides of the ladder.
            black_box(book.match_incoming(Side::Bid, 10_500, 5_000));
            black_box(book.match_incoming(Side::Ask, 9_500, 5_000));
        });
    });

    group.finish();
}

criterion_group!(
    benches,
    bench_zero_alloc_order_lifecycle,
    bench_matching_throughput
);
criterion_main!(benches);
