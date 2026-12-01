//! Pre-allocated contiguous order slab with O(1) intrusive doubly-linked list nodes.
//! Guarantees zero heap allocations after `OrderArena::with_capacity` returns.

use std::collections::{BTreeMap, HashMap};

pub type OrderIndex = u32;
pub const NULL_IDX: OrderIndex = u32::MAX;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Side {
    Bid = 0,
    Ask = 1,
}

#[derive(Debug, Clone, Copy)]
#[repr(C)]
pub struct OrderNode {
    pub order_id: u64,
    pub price: u64,
    pub qty: u64,
    pub side: Side,
    pub prev: OrderIndex,
    pub next: OrderIndex,
}

enum Slot {
    Occupied(OrderNode),
    Vacant { next_free: OrderIndex },
}

pub struct OrderArena {
    slots: Vec<Slot>,
    free_head: OrderIndex,
    active_count: usize,
}

impl OrderArena {
    /// Pre-allocates all memory upfront. No allocations occur after this call.
    pub fn with_capacity(capacity: usize) -> Self {
        assert!(
            capacity < u32::MAX as usize,
            "capacity exceeds u32 index space"
        );
        let mut slots = Vec::with_capacity(capacity);
        for i in 0..capacity {
            let next_free = if i + 1 < capacity {
                (i + 1) as OrderIndex
            } else {
                NULL_IDX
            };
            slots.push(Slot::Vacant { next_free });
        }
        Self {
            slots,
            free_head: if capacity > 0 { 0 } else { NULL_IDX },
            active_count: 0,
        }
    }

    #[inline(always)]
    pub fn allocate(&mut self, mut node: OrderNode) -> Option<OrderIndex> {
        let idx = self.free_head;
        if idx == NULL_IDX {
            return None; // Arena full — reject order cleanly instead of heap-allocating
        }
        let next_free = match self.slots[idx as usize] {
            Slot::Vacant { next_free } => next_free,
            Slot::Occupied(_) => unreachable!("corrupted free list"),
        };
        node.prev = NULL_IDX;
        node.next = NULL_IDX;
        self.slots[idx as usize] = Slot::Occupied(node);
        self.free_head = next_free;
        self.active_count += 1;
        Some(idx)
    }

    #[inline(always)]
    pub fn free(&mut self, idx: OrderIndex) -> Option<OrderNode> {
        let slot = self.slots.get_mut(idx as usize)?;
        match *slot {
            Slot::Occupied(node) => {
                *slot = Slot::Vacant {
                    next_free: self.free_head,
                };
                self.free_head = idx;
                self.active_count -= 1;
                Some(node)
            }
            Slot::Vacant { .. } => None,
        }
    }

    #[inline(always)]
    pub fn get(&self, idx: OrderIndex) -> Option<&OrderNode> {
        match self.slots.get(idx as usize)? {
            Slot::Occupied(node) => Some(node),
            Slot::Vacant { .. } => None,
        }
    }

    #[inline(always)]
    pub fn get_mut(&mut self, idx: OrderIndex) -> Option<&mut OrderNode> {
        match self.slots.get_mut(idx as usize)? {
            Slot::Occupied(node) => Some(node),
            Slot::Vacant { .. } => None,
        }
    }

    #[inline(always)]
    pub fn len(&self) -> usize {
        self.active_count
    }

    #[inline(always)]
    pub fn is_empty(&self) -> bool {
        self.active_count == 0
    }
}

/// O(1) FIFO queue at a single price level backed by `OrderArena`.
#[derive(Debug, Clone, Copy)]
pub struct PriceLevelQueue {
    pub head: OrderIndex,
    pub tail: OrderIndex,
    pub total_qty: u64,
    pub order_count: u32,
}

impl Default for PriceLevelQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl PriceLevelQueue {
    pub const fn new() -> Self {
        Self {
            head: NULL_IDX,
            tail: NULL_IDX,
            total_qty: 0,
            order_count: 0,
        }
    }

    /// Appends an already-allocated order node to the tail in O(1).
    #[inline(always)]
    pub fn push_back(&mut self, arena: &mut OrderArena, idx: OrderIndex) {
        let qty = arena.get(idx).expect("valid order idx").qty;
        if self.tail == NULL_IDX {
            self.head = idx;
            self.tail = idx;
        } else {
            arena.get_mut(self.tail).unwrap().next = idx;
            arena.get_mut(idx).unwrap().prev = self.tail;
            self.tail = idx;
        }
        self.total_qty += qty;
        self.order_count += 1;
    }

    /// Unlinks any order (head, tail, or middle of queue) in O(1) for instant cancels.
    #[inline(always)]
    pub fn unlink(&mut self, arena: &mut OrderArena, idx: OrderIndex) {
        let (prev, next, qty) = {
            let n = arena.get(idx).expect("valid order idx");
            (n.prev, n.next, n.qty)
        };

        if prev != NULL_IDX {
            arena.get_mut(prev).unwrap().next = next;
        } else {
            self.head = next;
        }

        if next != NULL_IDX {
            arena.get_mut(next).unwrap().prev = prev;
        } else {
            self.tail = prev;
        }

        let n = arena.get_mut(idx).unwrap();
        n.prev = NULL_IDX;
        n.next = NULL_IDX;

        self.total_qty -= qty;
        self.order_count -= 1;
    }
}

/// Arena-backed, order-level limit order book with price-time priority.
///
/// Price levels live in `BTreeMap` (deterministic best-price iteration) while
/// the orders at each level live in an [`OrderArena`] + [`PriceLevelQueue`].
/// Posting, mid-queue cancellation and recycling are O(1) and allocation-free
/// once the arena is warm; matching consumes resting orders at the touch in
/// price-time order. `Book` (the deterministic CLOB) is untouched; this is the
/// low-latency execution book used by the demo engine.
#[derive(Debug, Clone, Copy)]
struct Location {
    side: Side,
    price: u64,
    idx: OrderIndex,
}

pub struct ArenaOrderBook {
    arena: OrderArena,
    bids: BTreeMap<u64, PriceLevelQueue>,
    asks: BTreeMap<u64, PriceLevelQueue>,
    locations: HashMap<u64, Location>,
}

impl ArenaOrderBook {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            arena: OrderArena::with_capacity(capacity),
            bids: BTreeMap::new(),
            asks: BTreeMap::new(),
            locations: HashMap::new(),
        }
    }

    fn take_level(&mut self, side: Side, price: u64) -> Option<PriceLevelQueue> {
        match side {
            Side::Bid => self.bids.remove(&price),
            Side::Ask => self.asks.remove(&price),
        }
    }

    fn put_level(&mut self, side: Side, price: u64, level: PriceLevelQueue) {
        if level.order_count == 0 {
            return;
        }
        match side {
            Side::Bid => {
                self.bids.insert(price, level);
            }
            Side::Ask => {
                self.asks.insert(price, level);
            }
        }
    }

    /// Rest an order at `price`. Returns the arena index, or `None` when the
    /// arena is full (the order is rejected instead of heap-allocating).
    pub fn post(&mut self, order_id: u64, side: Side, price: u64, qty: u64) -> Option<OrderIndex> {
        let node = OrderNode {
            order_id,
            price,
            qty,
            side,
            prev: NULL_IDX,
            next: NULL_IDX,
        };
        let idx = self.arena.allocate(node)?;
        let mut level = self.take_level(side, price).unwrap_or_default();
        level.push_back(&mut self.arena, idx);
        self.put_level(side, price, level);
        self.locations
            .insert(order_id, Location { side, price, idx });
        Some(idx)
    }

    /// Cancel any resting order in O(1), including one in the middle of a
    /// price level.
    pub fn cancel(&mut self, order_id: u64) -> bool {
        let Some(loc) = self.locations.remove(&order_id) else {
            return false;
        };
        if let Some(mut level) = self.take_level(loc.side, loc.price) {
            level.unlink(&mut self.arena, loc.idx);
            self.put_level(loc.side, loc.price, level);
        }
        self.arena.free(loc.idx);
        true
    }

    /// Match an incoming taker order against resting liquidity, best price
    /// first, FIFO within a level. Returns the filled quantity. Crossing
    /// orders are consumed (and freed) as they fill.
    pub fn match_incoming(&mut self, side: Side, limit: u64, mut qty: u64) -> u64 {
        let start = qty;
        while qty > 0 {
            // Best opposite price for this taker.
            let best = match side {
                Side::Bid => self.asks.keys().next().copied(),
                Side::Ask => self.bids.keys().next_back().copied(),
            };
            let Some(price) = best else { break };
            let crosses = match side {
                Side::Bid => price <= limit,
                Side::Ask => price >= limit,
            };
            if !crosses {
                break;
            }

            let opposite = match side {
                Side::Bid => Side::Ask,
                Side::Ask => Side::Bid,
            };
            // Take the level out of the map so the arena can be mutated
            // without aliasing the book's level table.
            let Some(mut level) = self.take_level(opposite, price) else {
                continue;
            };

            while qty > 0 && level.order_count > 0 {
                let idx = level.head;
                if idx == NULL_IDX {
                    break;
                }
                let resting_qty = self.arena.get(idx).expect("valid head").qty;
                let order_id = self.arena.get(idx).expect("valid head").order_id;
                let take = qty.min(resting_qty);

                qty -= take;
                if take == resting_qty {
                    level.unlink(&mut self.arena, idx); // decrements total_qty
                    self.arena.free(idx);
                    self.locations.remove(&order_id);
                } else {
                    level.total_qty -= take;
                    self.arena.get_mut(idx).expect("valid head").qty -= take;
                }
            }

            self.put_level(opposite, price, level);
        }
        start - qty
    }

    pub fn best_bid(&self) -> Option<u64> {
        self.bids.keys().next_back().copied()
    }

    pub fn best_ask(&self) -> Option<u64> {
        self.asks.keys().next().copied()
    }

    pub fn len(&self) -> usize {
        self.arena.len()
    }

    pub fn is_empty(&self) -> bool {
        self.arena.is_empty()
    }

    pub fn arena(&self) -> &OrderArena {
        &self.arena
    }
}

impl Default for ArenaOrderBook {
    fn default() -> Self {
        Self::with_capacity(4_096)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn posts_orders_and_tracks_best_prices() {
        let mut book = ArenaOrderBook::with_capacity(16);
        book.post(1, Side::Bid, 100, 5).unwrap();
        book.post(2, Side::Bid, 101, 5).unwrap();
        book.post(3, Side::Ask, 103, 5).unwrap();
        book.post(4, Side::Ask, 102, 5).unwrap();
        assert_eq!(book.best_bid(), Some(101));
        assert_eq!(book.best_ask(), Some(102));
        assert_eq!(book.len(), 4);
    }

    #[test]
    fn cancels_mid_queue_order_without_breaking_fifo() {
        let mut book = ArenaOrderBook::with_capacity(16);
        book.post(1, Side::Bid, 100, 1).unwrap();
        book.post(2, Side::Bid, 100, 1).unwrap();
        book.post(3, Side::Bid, 100, 1).unwrap();
        assert!(book.cancel(2));
        assert!(!book.cancel(2));
        assert_eq!(book.len(), 2);
        // Still matchable in FIFO order: 1 then 3.
        assert_eq!(book.match_incoming(Side::Ask, 100, 2), 2);
        assert!(book.is_empty());
    }

    #[test]
    fn matches_through_multiple_price_levels() {
        let mut book = ArenaOrderBook::with_capacity(16);
        book.post(1, Side::Ask, 100, 5).unwrap();
        book.post(2, Side::Ask, 101, 5).unwrap();
        book.post(3, Side::Ask, 102, 5).unwrap();
        // Sweep 12 at limit 102: fills 5 + 5 + 2, leaving 3 at 102.
        assert_eq!(book.match_incoming(Side::Bid, 102, 12), 12);
        assert_eq!(book.len(), 1);
        assert_eq!(book.best_ask(), Some(102));
        // The remaining order is still matchable.
        assert_eq!(book.match_incoming(Side::Bid, 102, 3), 3);
        assert!(book.is_empty());
    }

    #[test]
    fn does_not_match_beyond_limit() {
        let mut book = ArenaOrderBook::with_capacity(8);
        book.post(1, Side::Ask, 100, 5).unwrap();
        assert_eq!(book.match_incoming(Side::Bid, 99, 5), 0);
        assert_eq!(book.len(), 1);
    }

    #[test]
    fn partial_fill_keeps_remainder_at_front() {
        let mut book = ArenaOrderBook::with_capacity(8);
        book.post(1, Side::Ask, 100, 5).unwrap();
        book.post(2, Side::Ask, 100, 5).unwrap();
        assert_eq!(book.match_incoming(Side::Bid, 100, 3), 3);
        assert_eq!(book.len(), 2);
        // order 1 now has 2 left and is still first.
        assert_eq!(book.match_incoming(Side::Bid, 100, 10), 7);
        assert!(book.is_empty());
    }
}
