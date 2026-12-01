//! Shared engine state: the observable projection of positions, orders,
//! executions, market state and risk status.
//!
//! Everything here is behind interior mutability so that the control API,
//! observability and persistence can all read a consistent view without a
//! central lock.

use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::Arc;

use dashmap::DashMap;
use lq_types::{Exchange, OrderStatus, Symbol, TimestampMs};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::event::ExecutionEvent;
use crate::models::{Execution, Inventory, MarketState, Order, Position};

/// Latest engine hot-path latency percentiles, in nanoseconds. Published by the
/// matching/execution loop and read by the API and the WebSocket stream.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatencySnapshot {
    pub p50_ns: u64,
    pub p99_ns: u64,
    pub p999_ns: u64,
    pub max_ns: u64,
    pub sample_count: u64,
}

/// High-level risk status, updated by the risk engine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RiskStatus {
    /// Whether risk limits are actively enforced (always true in production;
    /// configurable off only for tests/demos).
    pub armed: bool,
    /// Kill switch engaged: no new orders may be submitted.
    pub halted: bool,
    pub halt_reason: Option<String>,
    pub updated_at: TimestampMs,
}

impl RiskStatus {
    pub fn armed() -> Self {
        Self {
            armed: true,
            halted: false,
            halt_reason: None,
            updated_at: TimestampMs::now(),
        }
    }
}

/// The shared observable state of the engine. Cheap to clone (Arc inside).
#[derive(Debug, Clone)]
pub struct EngineState {
    /// Positions keyed by `(Exchange, Symbol)`.
    pub positions: Arc<DashMap<(Exchange, Symbol), Position>>,
    /// Per-symbol inventory (aggregated across venues).
    pub inventory: Arc<DashMap<Symbol, Inventory>>,
    /// Orders keyed by order id.
    pub orders: Arc<DashMap<Uuid, Order>>,
    /// Executions keyed by execution id.
    pub executions: Arc<DashMap<Uuid, Execution>>,
    /// Latest computed market state per `(Exchange, Symbol)`.
    pub market_state: Arc<DashMap<(Exchange, Symbol), MarketState>>,
    /// Current risk status.
    pub risk: Arc<RwLock<RiskStatus>>,
    /// Latest hot-path latency percentiles, published by the engine loop.
    pub latency: Arc<RwLock<LatencySnapshot>>,
    pub strategy_running: Arc<AtomicBool>,
    pub started_at: TimestampMs,
}

impl EngineState {
    pub fn new() -> Self {
        Self {
            positions: Arc::new(DashMap::new()),
            inventory: Arc::new(DashMap::new()),
            orders: Arc::new(DashMap::new()),
            executions: Arc::new(DashMap::new()),
            market_state: Arc::new(DashMap::new()),
            risk: Arc::new(RwLock::new(RiskStatus::armed())),
            latency: Arc::new(RwLock::new(LatencySnapshot::default())),
            strategy_running: Arc::new(AtomicBool::new(false)),
            started_at: TimestampMs::now(),
        }
    }

    pub fn is_strategy_running(&self) -> bool {
        self.strategy_running.load(AtomicOrdering::SeqCst)
    }

    pub fn set_strategy_running(&self, running: bool) {
        self.strategy_running.store(running, AtomicOrdering::SeqCst);
    }

    pub fn risk_snapshot(&self) -> RiskStatus {
        self.risk.read().clone()
    }

    /// Publish the latest hot-path latency percentiles.
    pub fn set_latency(&self, snapshot: LatencySnapshot) {
        *self.latency.write() = snapshot;
    }

    /// Read the latest hot-path latency percentiles.
    pub fn latency_snapshot(&self) -> LatencySnapshot {
        *self.latency.read()
    }

    pub fn is_halted(&self) -> bool {
        self.risk.read().halted
    }

    /// Record a position update.
    pub fn update_position(&self, position: Position) {
        let key = (position.venue, position.symbol.clone());
        self.positions.insert(key, position);
    }

    /// Reconcile the observable order projection with an execution event.
    pub fn apply_execution_event(&self, event: &ExecutionEvent) {
        match event {
            ExecutionEvent::New { order_id, .. } => {
                self.set_order_status(*order_id, OrderStatus::Submitted);
            }
            ExecutionEvent::Acknowledged { order_id, .. } => {
                self.set_order_status(*order_id, OrderStatus::Acknowledged);
            }
            ExecutionEvent::CancelRequested { order_id, .. } => {
                self.set_order_status(*order_id, OrderStatus::CancelRequested);
            }
            ExecutionEvent::Cancelled { order_id, .. } => {
                self.set_order_status(*order_id, OrderStatus::Cancelled);
            }
            ExecutionEvent::Rejected { order_id, .. } => {
                self.set_order_status(*order_id, OrderStatus::Rejected);
            }
            ExecutionEvent::Expired { order_id, .. } => {
                self.set_order_status(*order_id, OrderStatus::Expired);
            }
            ExecutionEvent::Fill(f) => {
                let Some(mut order) = self.orders.get_mut(&f.order_id) else {
                    return;
                };
                let prev_filled = order.filled_quantity;
                order.filled_quantity += f.qty;
                order.avg_fill_price = Some(match order.avg_fill_price {
                    Some(prev) => {
                        let total = prev_filled + f.qty;
                        if total.is_zero() {
                            prev
                        } else {
                            (prev * prev_filled + f.price * f.qty) / total
                        }
                    }
                    None => f.price,
                });
                order.status = if order.remaining().is_zero() {
                    OrderStatus::Filled
                } else {
                    OrderStatus::PartiallyFilled
                };
                order.updated_at = f.event_ts;
            }
            ExecutionEvent::Trade { .. } => {}
        }
    }

    fn set_order_status(&self, order_id: Uuid, status: OrderStatus) {
        let Some(mut order) = self.orders.get_mut(&order_id) else {
            return;
        };
        order.status = status;
        order.updated_at = TimestampMs::now();
    }
}

impl Default for EngineState {
    fn default() -> Self {
        Self::new()
    }
}
