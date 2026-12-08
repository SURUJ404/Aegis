//! Risk-approved order capability.
//!
//! [`ApprovedOrder`] is the *only* value an [`ExecutionVenue`] accepts. Its
//! constructor is private to this crate, so the sole way to obtain one is to
//! call [`RiskEngine::approve_order_at`](crate::RiskEngine::approve_order_at).
//! This turns the risk engine into a capability boundary rather than a helper
//! that callers may forget to invoke.

use lq_core::models::Order;
use lq_types::{Price, TimestampMs};
use uuid::Uuid;

/// An order that has passed the risk gate and is cleared for dispatch.
///
/// The wrapped order is immutable: the mark price and approval timestamp are
/// frozen so downstream code cannot silently mutate quantity after approval.
#[derive(Debug, Clone)]
pub struct ApprovedOrder {
    order: Order,
    mark: Price,
    approved_at: TimestampMs,
}

impl ApprovedOrder {
    /// Construct a capability. `pub(crate)` on purpose: only the risk engine
    /// (in this crate) may mint one.
    pub(crate) fn new(order: Order, mark: Price, approved_at: TimestampMs) -> Self {
        Self {
            order,
            mark,
            approved_at,
        }
    }

    /// The approved order snapshot.
    pub fn order(&self) -> &Order {
        &self.order
    }

    pub fn order_id(&self) -> Uuid {
        self.order.order_id
    }

    pub fn client_order_id(&self) -> &str {
        &self.order.client_order_id
    }

    /// Mark price used for approval. Useful for downstream audit logs.
    pub fn mark(&self) -> Price {
        self.mark
    }

    pub fn approved_at(&self) -> TimestampMs {
        self.approved_at
    }

    /// Consume the capability and return the approved order.
    pub fn into_order(self) -> Order {
        self.order
    }
}
