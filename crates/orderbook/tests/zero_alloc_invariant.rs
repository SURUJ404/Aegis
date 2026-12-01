#![allow(unsafe_code)]
// The counting global allocator is the point of this test.
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};

use lq_orderbook::arena::{OrderArena, OrderNode, PriceLevelQueue, Side, NULL_IDX};

struct CountingAllocator;

static ALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);
static REALLOC_COUNT: AtomicUsize = AtomicUsize::new(0);

unsafe impl GlobalAlloc for CountingAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        ALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        unsafe { System.alloc(layout) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { System.dealloc(ptr, layout) }
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        REALLOC_COUNT.fetch_add(1, Ordering::Relaxed);
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

#[test]
fn hot_path_performs_zero_heap_allocations() {
    // 1. Pre-allocate capacity during startup phase
    let capacity = 16_384;
    let mut arena = OrderArena::with_capacity(capacity);
    let mut queue = PriceLevelQueue::new();
    let mut live_indices = Vec::with_capacity(capacity);

    // 2. Reset counters before entering the hot path
    ALLOC_COUNT.store(0, Ordering::SeqCst);
    REALLOC_COUNT.store(0, Ordering::SeqCst);

    // 3. Simulate 100,000 hot-path cycles (insert -> mid-queue cancel -> recycle)
    for seq in 0..100_000u64 {
        let idx = arena
            .allocate(OrderNode {
                order_id: seq,
                price: 5_000_000,
                qty: 10,
                side: Side::Bid,
                prev: NULL_IDX,
                next: NULL_IDX,
            })
            .expect("arena has capacity");

        queue.push_back(&mut arena, idx);
        live_indices.push(idx);

        // Once buffer hits 8,192 active orders, cancel from the middle of the FIFO queue
        if live_indices.len() >= 8_192 {
            let victim_pos = (seq as usize) % live_indices.len();
            let victim_idx = live_indices.swap_remove(victim_pos);
            queue.unlink(&mut arena, victim_idx);
            arena.free(victim_idx).expect("slot was occupied");
        }
    }

    // 4. Read counters BEFORE any drop/assert formatting can allocate
    let allocs = ALLOC_COUNT.load(Ordering::SeqCst);
    let reallocs = REALLOC_COUNT.load(Ordering::SeqCst);

    assert_eq!(
        allocs, 0,
        "Expected 0 heap allocations on hot path, got {allocs}"
    );
    assert_eq!(
        reallocs, 0,
        "Expected 0 heap reallocations on hot path, got {reallocs}"
    );
}
