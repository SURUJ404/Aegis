//! Shared engine state: the observable projection of positions, orders,
//! executions, market state and risk status.
//!
//! Everything here is behind interior mutability so that the control API,
//! observability and persistence can all read a consistent view without a
//! central lock.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::Arc;

use dashmap::DashMap;
use lq_types::{Amount, Exchange, OrderStatus, Side, Symbol, TimestampMs};
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::event::ExecutionEvent;
use crate::idempotency::IdempotencyStore;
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

/// Lifecycle of a single order's cash reservation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReservationStatus {
    /// Funds are held for the order and may not be reused.
    Active,
    /// The order was cancelled or rejected; held funds were returned.
    Released,
    /// The order's reserved notional was fully used by fills.
    Consumed,
}

/// A cash reservation belonging to exactly one order.
///
/// Reservations are keyed by order id so reserve/release/consume operations are
/// idempotent and partial fills can reconcile the remaining amount exactly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reservation {
    pub order_id: Uuid,
    pub original: Amount,
    pub remaining: Amount,
    pub status: ReservationStatus,
}

/// Ledger failures. All ledger arithmetic is checked and fails closed.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LedgerError {
    #[error("amount must be positive")]
    InvalidAmount,
    #[error("insufficient available cash")]
    InsufficientFunds,
    #[error("an active reservation already exists for this order")]
    DuplicateReservation,
    #[error("reservation not found for order")]
    UnknownReservation,
    #[error("reservation is not active")]
    ReservationNotActive,
    #[error("amount exceeds the reservation's remaining balance")]
    ExceedsReservation,
    #[error("ledger arithmetic overflow")]
    Overflow,
}

/// Virtual quote-currency account backing paper/demo trading.
///
/// All values are `rust_decimal::Decimal`; no `f64` is used for authoritative
/// balances. Resting BUY orders reserve cash so the same funds cannot be spent
/// twice. Mutations are expected to be serialized by the owning `RwLock`.
#[derive(Debug, Clone)]
pub struct PaperAccount {
    pub initial_balance: Amount,
    pub cash: Amount,
    pub reserved_cash: Amount,
    pub fees_paid: Amount,
    reservations: HashMap<Uuid, Reservation>,
}

impl PaperAccount {
    /// A funded account. Zero is allowed and means "balance checks disabled".
    pub fn seeded(initial_balance: Amount) -> Self {
        Self {
            initial_balance,
            cash: initial_balance,
            reserved_cash: Amount::ZERO,
            fees_paid: Amount::ZERO,
            reservations: HashMap::new(),
        }
    }

    /// Cash available for new orders after subtracting active reservations.
    pub fn available_cash(&self) -> Amount {
        (self.cash - self.reserved_cash).max(Amount::ZERO)
    }

    /// Look up a reservation, including terminal ones kept for audit.
    pub fn reservation(&self, order_id: Uuid) -> Option<&Reservation> {
        self.reservations.get(&order_id)
    }

    /// Number of reservations still holding funds.
    pub fn active_reservations(&self) -> usize {
        self.reservations
            .values()
            .filter(|r| r.status == ReservationStatus::Active)
            .count()
    }

    /// Sum of active reservation balances. Must equal `reserved_cash`.
    pub fn reserved_total(&self) -> Amount {
        self.reservations
            .values()
            .filter(|r| r.status == ReservationStatus::Active)
            .fold(Amount::ZERO, |acc, r| acc + r.remaining)
    }

    /// Reserve cash for a specific order.
    pub fn reserve_cash(&mut self, order_id: Uuid, amount: Amount) -> Result<(), LedgerError> {
        if amount <= Amount::ZERO {
            return Err(LedgerError::InvalidAmount);
        }
        if self.reservations.contains_key(&order_id) {
            return Err(LedgerError::DuplicateReservation);
        }
        if amount > self.available_cash() {
            return Err(LedgerError::InsufficientFunds);
        }
        self.reserved_cash = self
            .reserved_cash
            .checked_add(amount)
            .ok_or(LedgerError::Overflow)?;
        self.reservations.insert(
            order_id,
            Reservation {
                order_id,
                original: amount,
                remaining: amount,
                status: ReservationStatus::Active,
            },
        );
        debug_assert_eq!(self.reserved_cash, self.reserved_total());
        Ok(())
    }

    /// Release whatever remains of an order's reservation.
    ///
    /// Duplicate cancels and releasing an already-filled order are harmless
    /// no-ops; this keeps cancel/fill races from double-releasing funds.
    pub fn release_reserved_cash(&mut self, order_id: Uuid) -> Result<Amount, LedgerError> {
        let Some(reservation) = self.reservations.get_mut(&order_id) else {
            return Ok(Amount::ZERO);
        };
        if reservation.status != ReservationStatus::Active {
            return Ok(Amount::ZERO);
        }
        let released = reservation.remaining;
        self.reserved_cash = self
            .reserved_cash
            .checked_sub(released)
            .ok_or(LedgerError::Overflow)?;
        reservation.remaining = Amount::ZERO;
        reservation.status = ReservationStatus::Released;
        debug_assert_eq!(self.reserved_cash, self.reserved_total());
        Ok(released)
    }

    /// Consume reserved notional as an order fills. The caller applies the cash
    /// movement separately with [`PaperAccount::apply_fill`].
    pub fn consume_reserved_cash(
        &mut self,
        order_id: Uuid,
        amount: Amount,
    ) -> Result<(), LedgerError> {
        if amount <= Amount::ZERO {
            return Err(LedgerError::InvalidAmount);
        }
        let Some(reservation) = self.reservations.get_mut(&order_id) else {
            return Err(LedgerError::UnknownReservation);
        };
        if reservation.status != ReservationStatus::Active {
            return Err(LedgerError::ReservationNotActive);
        }
        if amount > reservation.remaining {
            return Err(LedgerError::ExceedsReservation);
        }
        self.reserved_cash = self
            .reserved_cash
            .checked_sub(amount)
            .ok_or(LedgerError::Overflow)?;
        reservation.remaining = reservation
            .remaining
            .checked_sub(amount)
            .ok_or(LedgerError::Overflow)?;
        if reservation.remaining.is_zero() {
            reservation.status = ReservationStatus::Consumed;
        }
        debug_assert_eq!(self.reserved_cash, self.reserved_total());
        Ok(())
    }

    /// Apply a fill's cash flow and fees:
    /// BUY  → `cash -= price*qty + fee`
    /// SELL → `cash += price*qty - fee`
    pub fn apply_fill(
        &mut self,
        side: Side,
        price: Amount,
        qty: Amount,
        fee: Amount,
    ) -> Result<(), LedgerError> {
        if price <= Amount::ZERO || qty <= Amount::ZERO || fee < Amount::ZERO {
            return Err(LedgerError::InvalidAmount);
        }
        let notional = price.checked_mul(qty).ok_or(LedgerError::Overflow)?;
        match side {
            Side::Bid => {
                let debit = notional.checked_add(fee).ok_or(LedgerError::Overflow)?;
                if debit > self.cash {
                    return Err(LedgerError::InsufficientFunds);
                }
                self.cash = self.cash.checked_sub(debit).ok_or(LedgerError::Overflow)?;
            }
            Side::Ask => {
                let credit = notional.checked_sub(fee).ok_or(LedgerError::Overflow)?;
                self.cash = self.cash.checked_add(credit).ok_or(LedgerError::Overflow)?;
            }
        }
        self.fees_paid = self
            .fees_paid
            .checked_add(fee)
            .ok_or(LedgerError::Overflow)?;
        Ok(())
    }

    /// Serialize the account's observable values.
    pub fn snapshot(&self) -> PaperAccountSnapshot {
        PaperAccountSnapshot {
            initial_balance: self.initial_balance,
            cash: self.cash,
            reserved_cash: self.reserved_cash,
            available_cash: self.available_cash(),
            fees_paid: self.fees_paid,
            active_reservations: self.active_reservations(),
        }
    }
}

impl Default for PaperAccount {
    fn default() -> Self {
        Self::seeded(Amount::ZERO)
    }
}

/// Read-only view of the paper account for API/UI consumers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PaperAccountSnapshot {
    pub initial_balance: Amount,
    pub cash: Amount,
    pub reserved_cash: Amount,
    pub available_cash: Amount,
    pub fees_paid: Amount,
    pub active_reservations: usize,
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
    /// Authoritative virtual account for paper/demo orders.
    pub paper_account: Arc<RwLock<PaperAccount>>,
    /// True when the engine is running in paper/demo execution mode.
    pub demo_mode: Arc<AtomicBool>,
    /// Idempotency registry for order/cancel command ingress.
    pub idempotency: Arc<IdempotencyStore>,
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
            paper_account: Arc::new(RwLock::new(PaperAccount::default())),
            demo_mode: Arc::new(AtomicBool::new(false)),
            idempotency: Arc::new(IdempotencyStore::new()),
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

    /// Seed/replace the authoritative virtual account and enter demo mode.
    pub fn seed_paper_account(&self, initial_balance: Amount) {
        *self.paper_account.write() = PaperAccount::seeded(initial_balance);
        self.demo_mode.store(true, AtomicOrdering::SeqCst);
    }

    /// Read-only snapshot of cash, reservations and fees.
    pub fn paper_account_snapshot(&self) -> PaperAccountSnapshot {
        self.paper_account.read().snapshot()
    }

    pub fn is_demo_mode(&self) -> bool {
        self.demo_mode.load(AtomicOrdering::SeqCst)
    }

    pub fn set_demo_mode(&self, enabled: bool) {
        self.demo_mode.store(enabled, AtomicOrdering::SeqCst);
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

    /// Overwrite an order's projected status (used by dispatch/reconciliation).
    pub fn set_order_status(&self, order_id: Uuid, status: OrderStatus) {
        self.set_order_status_at(order_id, status, TimestampMs::now());
    }

    /// Status update with an explicit event timestamp.
    pub fn set_order_status_at(&self, order_id: Uuid, status: OrderStatus, at: TimestampMs) {
        let Some(mut order) = self.orders.get_mut(&order_id) else {
            return;
        };
        order.status = status;
        order.updated_at = at;
    }

    /// Locate an order by its client-supplied id. Used to reconcile orders
    /// whose submit timed out and whose venue id is therefore unknown.
    pub fn find_order_by_client_order_id(&self, client_order_id: &str) -> Option<Order> {
        self.orders
            .iter()
            .find(|o| o.client_order_id == client_order_id)
            .map(|o| o.clone())
    }
}

impl Default for EngineState {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod ledger_tests {
    use super::*;
    use rust_decimal_macros::dec;
    use std::thread;

    fn order_id() -> Uuid {
        Uuid::new_v4()
    }

    #[test]
    fn seeded_account_starts_flat() {
        let account = PaperAccount::seeded(dec!(100_000));
        assert_eq!(account.initial_balance, dec!(100_000));
        assert_eq!(account.cash, dec!(100_000));
        assert_eq!(account.reserved_cash, Amount::ZERO);
        assert_eq!(account.available_cash(), dec!(100_000));
        assert_eq!(account.fees_paid, Amount::ZERO);
        assert_eq!(account.active_reservations(), 0);
    }

    #[test]
    fn reserve_exact_available_succeeds() {
        let mut account = PaperAccount::seeded(dec!(100));
        let id = order_id();
        account.reserve_cash(id, dec!(100)).unwrap();
        assert_eq!(account.reserved_cash, dec!(100));
        assert_eq!(account.available_cash(), Amount::ZERO);
        assert_eq!(account.active_reservations(), 1);
        assert_eq!(account.reserved_total(), account.reserved_cash);
        assert_eq!(
            account.reservation(id).unwrap().status,
            ReservationStatus::Active
        );
    }

    #[test]
    fn cannot_reserve_one_quote_atom_more_than_available() {
        let mut account = PaperAccount::seeded(dec!(100));
        account.reserve_cash(order_id(), dec!(100)).unwrap();
        // 1e-8 is one atom at the quote precision used by `Qty`/`Amount`.
        let one_atom = Amount::new(1, 8);
        assert_eq!(
            account.reserve_cash(order_id(), one_atom),
            Err(LedgerError::InsufficientFunds)
        );
        assert_eq!(account.available_cash(), Amount::ZERO);
    }

    #[test]
    fn duplicate_reserve_is_rejected_and_does_not_overdraw() {
        let mut account = PaperAccount::seeded(dec!(100));
        let id = order_id();
        account.reserve_cash(id, dec!(60)).unwrap();
        assert_eq!(
            account.reserve_cash(id, dec!(60)),
            Err(LedgerError::DuplicateReservation)
        );
        assert_eq!(account.reserved_cash, dec!(60));
    }

    #[test]
    fn release_is_idempotent() {
        let mut account = PaperAccount::seeded(dec!(100));
        let id = order_id();
        account.reserve_cash(id, dec!(75)).unwrap();
        assert_eq!(account.release_reserved_cash(id).unwrap(), dec!(75));
        assert_eq!(account.available_cash(), dec!(100));
        assert_eq!(account.reserved_cash, Amount::ZERO);
        // Duplicate cancel / unknown order is a harmless no-op.
        assert_eq!(account.release_reserved_cash(id).unwrap(), Amount::ZERO);
        assert_eq!(
            account.release_reserved_cash(order_id()).unwrap(),
            Amount::ZERO
        );
        assert_eq!(account.reserved_cash, Amount::ZERO);
    }

    #[test]
    fn partial_fill_consumes_reserve_and_releases_excess() {
        let mut account = PaperAccount::seeded(dec!(100));
        let id = order_id();
        account.reserve_cash(id, dec!(100)).unwrap();
        account.consume_reserved_cash(id, dec!(40)).unwrap();
        assert_eq!(account.reserved_cash, dec!(60));
        assert_eq!(account.reserved_total(), dec!(60));
        let reservation = account.reservation(id).unwrap();
        assert_eq!(reservation.remaining, dec!(60));
        assert_eq!(reservation.status, ReservationStatus::Active);

        assert_eq!(account.release_reserved_cash(id).unwrap(), dec!(60));
        assert_eq!(account.reserved_cash, Amount::ZERO);
        assert_eq!(
            account.reservation(id).unwrap().status,
            ReservationStatus::Released
        );
    }

    #[test]
    fn full_consume_marks_reservation_consumed() {
        let mut account = PaperAccount::seeded(dec!(100));
        let id = order_id();
        account.reserve_cash(id, dec!(30)).unwrap();
        account.consume_reserved_cash(id, dec!(30)).unwrap();
        assert_eq!(account.reserved_cash, Amount::ZERO);
        assert_eq!(
            account.reservation(id).unwrap().status,
            ReservationStatus::Consumed
        );
        // Releasing after a full fill is a harmless no-op.
        assert_eq!(account.release_reserved_cash(id).unwrap(), Amount::ZERO);
    }

    #[test]
    fn consume_more_than_reserved_fails() {
        let mut account = PaperAccount::seeded(dec!(100));
        let id = order_id();
        account.reserve_cash(id, dec!(30)).unwrap();
        assert_eq!(
            account.consume_reserved_cash(id, dec!(31)),
            Err(LedgerError::ExceedsReservation)
        );
        assert_eq!(
            account.consume_reserved_cash(order_id(), dec!(1)),
            Err(LedgerError::UnknownReservation)
        );
    }

    #[test]
    fn invalid_amounts_fail_closed() {
        let mut account = PaperAccount::seeded(dec!(100));
        assert_eq!(
            account.reserve_cash(order_id(), Amount::ZERO),
            Err(LedgerError::InvalidAmount)
        );
        assert_eq!(
            account.reserve_cash(order_id(), dec!(-1)),
            Err(LedgerError::InvalidAmount)
        );
        assert_eq!(
            account.consume_reserved_cash(order_id(), dec!(-1)),
            Err(LedgerError::InvalidAmount)
        );
    }

    #[test]
    fn buy_fill_debits_cash_and_fees() {
        let mut account = PaperAccount::seeded(dec!(1000));
        account
            .apply_fill(Side::Bid, dec!(100), dec!(0.5), dec!(0.1))
            .unwrap();
        assert_eq!(account.cash, dec!(1000) - dec!(50) - dec!(0.1));
        assert_eq!(account.fees_paid, dec!(0.1));
    }

    #[test]
    fn sell_fill_credits_cash_minus_fees() {
        let mut account = PaperAccount::seeded(dec!(1000));
        account
            .apply_fill(Side::Ask, dec!(100), dec!(0.5), dec!(0.1))
            .unwrap();
        assert_eq!(account.cash, dec!(1000) + dec!(50) - dec!(0.1));
        assert_eq!(account.fees_paid, dec!(0.1));
    }

    #[test]
    fn buy_fill_cannot_overspend() {
        let mut account = PaperAccount::seeded(dec!(10));
        assert_eq!(
            account.apply_fill(Side::Bid, dec!(6), dec!(2), Amount::ZERO),
            Err(LedgerError::InsufficientFunds)
        );
        assert_eq!(account.cash, dec!(10));
    }

    #[test]
    fn sell_fill_overflow_fails_safely() {
        let mut account = PaperAccount::seeded(Amount::MAX);
        assert_eq!(
            account.apply_fill(Side::Ask, Amount::ONE, Amount::ONE, Amount::ZERO),
            Err(LedgerError::Overflow)
        );
        assert_eq!(account.cash, Amount::MAX);
    }

    #[test]
    fn concurrent_reservations_cannot_overdraw() {
        let account = Arc::new(RwLock::new(PaperAccount::seeded(dec!(100))));
        let first = Arc::clone(&account);
        let second = Arc::clone(&account);
        let first_id = order_id();
        let second_id = order_id();

        let a = thread::spawn(move || first.write().reserve_cash(first_id, dec!(80)).is_ok());
        let b = thread::spawn(move || second.write().reserve_cash(second_id, dec!(80)).is_ok());
        let successes = usize::from(a.join().unwrap()) + usize::from(b.join().unwrap());

        assert_eq!(successes, 1);
        let account = account.read();
        assert_eq!(account.reserved_cash, dec!(80));
        assert_eq!(account.available_cash(), dec!(20));
        assert_eq!(account.reserved_total(), account.reserved_cash);
    }

    #[test]
    fn engine_state_seeds_and_snapshots_account() {
        let state = EngineState::new();
        assert!(!state.is_demo_mode());
        state.seed_paper_account(dec!(2500));
        assert!(state.is_demo_mode());

        let snapshot = state.paper_account_snapshot();
        assert_eq!(snapshot.cash, dec!(2500));
        assert_eq!(snapshot.available_cash, dec!(2500));
        assert_eq!(snapshot.active_reservations, 0);

        state
            .paper_account
            .write()
            .reserve_cash(order_id(), dec!(500))
            .unwrap();
        let snapshot = state.paper_account_snapshot();
        assert_eq!(snapshot.reserved_cash, dec!(500));
        assert_eq!(snapshot.available_cash, dec!(2000));
        assert_eq!(snapshot.active_reservations, 1);
    }
}
