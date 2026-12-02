//! Deterministic read-model projection of the index event stream.
//!
//! The projection is a pure fold over [`IndexEventEnvelope`]s ordered by
//! `global_seq`. It never reads a clock or the network. A duplicate sequence is
//! ignored (idempotent redelivery); a gap is a hard error so the indexer can
//! fail closed and rebuild from its checkpoint instead of serving a corrupt
//! view.

use std::collections::{BTreeMap, BTreeSet};

use lq_sequencer::{
    IndexAdl, IndexEventEnvelope, IndexFill, IndexFunding, IndexLiquidation, IndexOracle,
    IndexOrder, IndexPosition, IndexRejection, IndexTransfer, INDEX_EVENT_VERSION,
};
use lq_types::OrderStatus;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Keep bounded history so a long-running indexer does not grow without limit.
const MAX_LOG_EVENTS: usize = 100_000;

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ProjectionError {
    #[error("unsupported event version {got}, expected {expected}")]
    Version { got: u32, expected: u32 },
    #[error("sequence gap: expected global {expected}, got {got}")]
    Gap { expected: u64, got: u64 },
    #[error("market sequence gap for {market}: expected {expected}, got {got}")]
    MarketGap {
        market: String,
        expected: u64,
        got: u64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MarketSequence {
    pub market: String,
    pub market_seq: u64,
}

/// The materialized read model.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Projection {
    pub last_global_seq: u64,
    pub state_hash: String,
    pub markets: BTreeMap<String, MarketSequence>,
    pub orders: BTreeMap<Uuid, IndexOrder>,
    pub fills: Vec<IndexFill>,
    pub positions: BTreeMap<String, IndexPosition>,
    pub funding: Vec<IndexFunding>,
    pub transfers: Vec<IndexTransfer>,
    pub liquidations: Vec<IndexLiquidation>,
    pub adl: Vec<IndexAdl>,
    pub oracle: BTreeMap<String, IndexOracle>,
    pub rejections: Vec<IndexRejection>,
}

pub fn market_key(market: &lq_sequencer::MarketId) -> String {
    format!("{}:{}", market.venue.as_str(), market.symbol.as_str())
}

pub fn position_key(subaccount: u64, market: &lq_sequencer::MarketId) -> String {
    format!("{subaccount}:{}", market_key(market))
}

impl Projection {
    pub fn new() -> Self {
        Self::default()
    }

    /// Apply one envelope. Returns `true` when it advanced the projection and
    /// `false` when it was an already-seen duplicate.
    pub fn apply(&mut self, envelope: &IndexEventEnvelope) -> Result<bool, ProjectionError> {
        if envelope.version != INDEX_EVENT_VERSION {
            return Err(ProjectionError::Version {
                got: envelope.version,
                expected: INDEX_EVENT_VERSION,
            });
        }
        let seq = envelope.global_seq();
        if seq <= self.last_global_seq {
            return Ok(false);
        }
        let expected = self.last_global_seq + 1;
        if seq != expected {
            return Err(ProjectionError::Gap { expected, got: seq });
        }

        let mkey = market_key(envelope.market());
        if let Some(prev) = self.markets.get(&mkey) {
            let expected_market = prev.market_seq + 1;
            if envelope.market_seq() != expected_market {
                return Err(ProjectionError::MarketGap {
                    market: mkey,
                    expected: expected_market,
                    got: envelope.market_seq(),
                });
            }
        }
        self.markets.insert(
            mkey,
            MarketSequence {
                market: envelope.market().to_string(),
                market_seq: envelope.market_seq(),
            },
        );

        for order in &envelope.orders {
            // Order snapshots carry immutable placement fields on every event.
            // Preserve the first-seen values (especially `subaccount`, which the
            // state machine forgets for terminal orders) and only advance the
            // mutable lifecycle fields.
            match self.orders.get(&order.order_id).cloned() {
                Some(mut existing) => {
                    existing.filled_quantity = order.filled_quantity;
                    existing.status = order.status;
                    existing.updated_ts_ms = order.updated_ts_ms;
                    self.orders.insert(order.order_id, existing);
                }
                None => {
                    self.orders.insert(order.order_id, order.clone());
                }
            }
        }
        for fill in &envelope.fills {
            if !self.fills.iter().any(|f| f.fill_id == fill.fill_id) {
                self.fills.push(fill.clone());
            }
        }
        for position in &envelope.positions {
            self.positions.insert(
                position_key(position.subaccount, &position.market),
                position.clone(),
            );
        }
        self.funding.extend(envelope.funding.iter().cloned());
        self.transfers.extend(envelope.transfers.iter().cloned());
        self.liquidations
            .extend(envelope.liquidations.iter().cloned());
        self.adl.extend(envelope.adl.iter().cloned());
        for oracle in &envelope.oracle {
            self.oracle
                .insert(market_key(&oracle.market), oracle.clone());
        }
        self.rejections.extend(envelope.rejections.iter().cloned());

        trim(&mut self.fills);
        trim(&mut self.funding);
        trim(&mut self.transfers);
        trim(&mut self.liquidations);
        trim(&mut self.adl);
        trim(&mut self.rejections);

        self.last_global_seq = seq;
        self.state_hash = envelope.state_hash.clone();
        Ok(true)
    }

    // ---- read helpers -----------------------------------------------------

    pub fn order(&self, id: Uuid) -> Option<&IndexOrder> {
        self.orders.get(&id)
    }

    /// Open (non-terminal) orders, newest sequence first.
    pub fn open_orders(&self) -> Vec<IndexOrder> {
        let mut open: Vec<IndexOrder> = self
            .orders
            .values()
            .filter(|o| !o.status.is_terminal())
            .cloned()
            .collect();
        open.sort_by_key(|o| std::cmp::Reverse(o.updated_ts_ms));
        open
    }

    pub fn orders_for(&self, subaccount: Option<u64>, market: Option<&str>) -> Vec<IndexOrder> {
        let mut out: Vec<IndexOrder> = self
            .orders
            .values()
            .filter(|o| subaccount.map(|s| o.subaccount == s).unwrap_or(true))
            .filter(|o| {
                market
                    .map(|m| market_key(&o.market).eq_ignore_ascii_case(m))
                    .unwrap_or(true)
            })
            .cloned()
            .collect();
        out.sort_by_key(|o| std::cmp::Reverse(o.updated_ts_ms));
        out
    }

    /// Most recent fills first.
    pub fn recent_fills(&self, market: Option<&str>, limit: usize) -> Vec<IndexFill> {
        let mut out: Vec<IndexFill> = self
            .fills
            .iter()
            .rev()
            .filter(|f| {
                market
                    .map(|m| market_key(&f.market).eq_ignore_ascii_case(m))
                    .unwrap_or(true)
            })
            .take(limit)
            .cloned()
            .collect();
        out.reverse();
        out
    }

    pub fn positions_for(&self, subaccount: Option<u64>) -> Vec<IndexPosition> {
        self.positions
            .values()
            .filter(|p| subaccount.map(|s| p.subaccount == s).unwrap_or(true))
            .cloned()
            .collect()
    }

    /// Counters useful for health dashboards.
    pub fn counts(&self) -> ProjectionCounts {
        ProjectionCounts {
            orders: self.orders.len(),
            open_orders: self
                .orders
                .values()
                .filter(|o| !o.status.is_terminal())
                .count(),
            fills: self.fills.len(),
            positions: self.positions.len(),
            funding: self.funding.len(),
            rejections: self.rejections.len(),
        }
    }

    /// Deterministic inventory of all known order ids/status pairs (used in
    /// tests to compare restart recovery).
    pub fn order_statuses(&self) -> Vec<(Uuid, OrderStatus)> {
        let mut out: Vec<(Uuid, OrderStatus)> = self
            .orders
            .values()
            .map(|o| (o.order_id, o.status))
            .collect();
        out.sort_by_key(|(id, _)| *id);
        out
    }

    /// Validate internal consistency (used by tests and a health endpoint).
    pub fn validate(&self) -> Result<(), String> {
        let mut seen = BTreeSet::new();
        for fill in &self.fills {
            if !seen.insert(fill.fill_id.clone()) {
                return Err(format!("duplicate fill id {}", fill.fill_id));
            }
        }
        for order in self.orders.values() {
            if order.filled_quantity < rust_decimal::Decimal::ZERO {
                return Err(format!("negative filled quantity for {}", order.order_id));
            }
            if order.filled_quantity > order.quantity {
                return Err(format!("overfilled order {}", order.order_id));
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectionCounts {
    pub orders: usize,
    pub open_orders: usize,
    pub fills: usize,
    pub positions: usize,
    pub funding: usize,
    pub rejections: usize,
}

fn trim<T>(items: &mut Vec<T>) {
    if items.len() > MAX_LOG_EVENTS {
        let excess = items.len() - MAX_LOG_EVENTS;
        items.drain(0..excess);
    }
}
