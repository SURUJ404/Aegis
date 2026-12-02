//! Durable index/read-model events derived from applied log entries.
//!
//! The sequencer remains the source of truth. For every successfully applied
//! entry the state machine can emit a self-contained [`IndexEventEnvelope`]
//! containing the command, the full snapshots of every touched order, the
//! fills, position deltas and funding/transfer/liquidation effects. Publishing
//! is deliberately **outside** the state machine: an [`EventSink`] is notified
//! after the WAL append and apply have completed, so indexing can never change
//! a money-path decision.
//!
//! Envelopes are ordered by `entry.global_seq`. Consumers must reject gaps and
//! ignore duplicates, making redelivery idempotent.

use lq_types::{OrderStatus, OrderType, Price, Qty, Side, TimeInForce};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::entry::{LogEntry, MarketId};

/// Bumped whenever the wire schema changes incompatibly.
pub const INDEX_EVENT_VERSION: u32 = 1;

/// Full snapshot of one order after an entry was applied.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexOrder {
    pub order_id: Uuid,
    pub client_order_id: String,
    pub market: MarketId,
    pub subaccount: u64,
    pub side: Side,
    pub order_type: OrderType,
    pub price: Option<Price>,
    pub quantity: Qty,
    pub filled_quantity: Qty,
    pub status: OrderStatus,
    pub time_in_force: TimeInForce,
    pub reduce_only: bool,
    pub owner: String,
    pub created_ts_ms: u64,
    pub updated_ts_ms: u64,
}

/// One executed trade, attributed to both subaccounts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexFill {
    /// Deterministic identity: `{global_seq}:{ordinal}`.
    pub fill_id: String,
    pub global_seq: u64,
    pub market: MarketId,
    pub taker_order_id: Uuid,
    pub maker_order_id: Uuid,
    pub taker_subaccount: u64,
    pub maker_subaccount: u64,
    pub taker_side: Side,
    pub price: Price,
    pub quantity: Qty,
    pub taker_fee: Decimal,
    pub maker_fee: Decimal,
    pub ts_ms: u64,
}

/// Position/cash snapshot for one touched `(subaccount, market)` pair.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexPosition {
    pub subaccount: u64,
    pub market: MarketId,
    pub base_qty: Qty,
    pub avg_entry: Price,
    pub collateral: Decimal,
    pub realized_pnl: Decimal,
    pub ts_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexFunding {
    pub market: MarketId,
    pub rate: Decimal,
    pub payments: Vec<(u64, Decimal)>,
    pub ts_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexTransfer {
    pub subaccount: u64,
    pub amount: Decimal,
    pub collateral_after: Decimal,
    pub ts_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexLiquidation {
    pub subaccount: u64,
    pub market: MarketId,
    pub quantity: Qty,
    pub book_filled: Qty,
    pub insurance_filled: Qty,
    pub limit_price: Price,
    pub ts_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexAdl {
    pub subaccount: u64,
    pub market: MarketId,
    pub quantity: Qty,
    pub price: Price,
    pub ts_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexOracle {
    pub market: MarketId,
    pub price: Price,
    pub sources: u8,
    pub ts_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexRejection {
    pub order_id: Uuid,
    pub market: MarketId,
    pub reason: String,
    pub ts_ms: u64,
}

/// Self-contained set of read-model changes produced by one applied entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IndexEventEnvelope {
    pub version: u32,
    /// The sequenced command (authoritative order/sequence information).
    pub entry: LogEntry,
    /// Full order snapshots for every order touched by this entry.
    #[serde(default)]
    pub orders: Vec<IndexOrder>,
    #[serde(default)]
    pub fills: Vec<IndexFill>,
    #[serde(default)]
    pub positions: Vec<IndexPosition>,
    #[serde(default)]
    pub funding: Vec<IndexFunding>,
    #[serde(default)]
    pub transfers: Vec<IndexTransfer>,
    #[serde(default)]
    pub liquidations: Vec<IndexLiquidation>,
    #[serde(default)]
    pub adl: Vec<IndexAdl>,
    #[serde(default)]
    pub margin_flags: Vec<u64>,
    #[serde(default)]
    pub oracle: Vec<IndexOracle>,
    #[serde(default)]
    pub rejections: Vec<IndexRejection>,
    /// Canonical state hash after applying `entry`.
    pub state_hash: String,
}

impl IndexEventEnvelope {
    pub fn global_seq(&self) -> u64 {
        self.entry.global_seq
    }

    pub fn market_seq(&self) -> u64 {
        self.entry.market_seq
    }

    pub fn market(&self) -> &MarketId {
        &self.entry.market
    }

    pub fn ts_ms(&self) -> u64 {
        self.entry.ts_ms
    }
}

/// Optional post-commit hook. Implementations must not panic and must not
/// block the sequencer: a Kafka publisher should enqueue onto an async task.
pub trait EventSink: Send + Sync {
    /// Publish one committed envelope. Errors are surfaced to the caller for
    /// logging/metrics; the entry is already durable in the WAL regardless.
    fn publish(&self, envelope: IndexEventEnvelope) -> Result<(), String>;
}
