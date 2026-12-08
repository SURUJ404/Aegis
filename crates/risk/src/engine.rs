//! Risk engine implementation.
//!
//! The risk engine sits **between strategy and execution**: no strategy may
//! submit an order that has not passed `validate_order`. It reads live state
//! from [`EngineState`] (positions, orders, realized PnL) and enforces the
//! configured limits.

use std::collections::{BTreeMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};

use lq_core::config::RiskConfig;
use lq_core::models::{MarketState, Order};
use lq_core::state::EngineState;
use lq_types::{Exchange, OrderStatus, Price, TimestampMs};
use parking_lot::Mutex;
use rust_decimal::Decimal;

use crate::approval::ApprovedOrder;
use crate::decision::{RiskCode, RiskDecision, RiskReason};

/// The risk engine. Thread-safe: shared behind `Arc` in the engine.
pub struct RiskEngine {
    cfg: RiskConfig,
    state: EngineState,
    kill_switch: AtomicBool,
    kill_switch_reason: Mutex<Option<String>>,
    /// Venues currently reconnecting.
    reconnecting: Mutex<Vec<Exchange>>,
    /// Timestamps of recent order submissions (sliding 1s window).
    order_times: Mutex<VecDeque<TimestampMs>>,
    /// Total rejects emitted (observability).
    rejects: Mutex<u64>,
    halts: Mutex<u64>,
    /// Reject count by reason code, for diagnostics and backtests.
    reject_reasons: Mutex<BTreeMap<String, u64>>,
}

impl RiskEngine {
    pub fn new(cfg: RiskConfig, state: EngineState) -> Self {
        Self {
            cfg,
            state,
            kill_switch: AtomicBool::new(false),
            kill_switch_reason: Mutex::new(None),
            reconnecting: Mutex::new(Vec::new()),
            order_times: Mutex::new(VecDeque::new()),
            rejects: Mutex::new(0),
            halts: Mutex::new(0),
            reject_reasons: Mutex::new(BTreeMap::new()),
        }
    }

    fn record_reject(&self, code: RiskCode) {
        *self.rejects.lock() += 1;
        *self
            .reject_reasons
            .lock()
            .entry(code.as_str().to_string())
            .or_default() += 1;
    }

    /// Engage or release the kill switch.
    pub fn set_kill_switch(&self, engaged: bool, reason: impl Into<String>) {
        self.kill_switch.store(engaged, AtomicOrdering::SeqCst);
        *self.kill_switch_reason.lock() = engaged.then(|| reason.into());
        tracing::warn!(engaged, "kill switch state changed");
    }

    pub fn is_halted(&self) -> bool {
        self.kill_switch.load(AtomicOrdering::SeqCst)
    }

    pub fn halt_reason(&self) -> Option<String> {
        self.kill_switch_reason.lock().clone()
    }

    /// Mark a venue as reconnecting; while reconnecting, orders on it are
    /// rejected. If configured, this also trips the kill switch.
    pub fn on_venue_reconnecting(&self, venue: Exchange) {
        self.reconnecting.lock().push(venue);
        if self.cfg.kill_switch_on_reconnect {
            self.set_kill_switch(true, format!("venue {venue} reconnecting"));
        }
    }

    pub fn on_venue_connected(&self, venue: Exchange) {
        self.reconnecting.lock().retain(|v| *v != venue);
    }

    pub fn is_venue_reconnecting(&self, venue: Exchange) -> bool {
        self.reconnecting.lock().contains(&venue)
    }

    pub fn stats(&self) -> (u64, u64) {
        (*self.rejects.lock(), *self.halts.lock())
    }

    /// Validate a resting/working order against every configured limit, using
    /// the wall clock for rate limiting. Backtests must use
    /// [`validate_order_at`](Self::validate_order_at) with simulated market
    /// time so runs stay deterministic.
    pub fn validate_order(&self, order: &Order, mark: Decimal) -> RiskDecision {
        self.validate_order_at(order, mark, TimestampMs::now())
    }

    /// Validate an order against every configured limit with an explicit
    /// "now" timestamp. The timestamp drives the sliding-window rate limiter
    /// only; all other checks are time-independent. Passing the market event
    /// timestamp in a backtest keeps the run byte-for-byte reproducible.
    pub fn validate_order_at(
        &self,
        order: &Order,
        mark: Decimal,
        now: TimestampMs,
    ) -> RiskDecision {
        if self.kill_switch.load(AtomicOrdering::SeqCst) {
            self.record_reject(RiskCode::KillSwitchEngaged);
            return RiskDecision::Reject(RiskReason::new(
                RiskCode::KillSwitchEngaged,
                self.halt_reason()
                    .unwrap_or_else(|| "kill switch engaged".into()),
            ));
        }

        if self.is_venue_reconnecting(order.venue) {
            self.record_reject(RiskCode::VenueReconnecting);
            return RiskDecision::Reject(RiskReason::new(
                RiskCode::VenueReconnecting,
                format!("venue {} is reconnecting", order.venue),
            ));
        }

        if !self.cfg.max_order_qty.is_zero() && order.quantity > self.cfg.max_order_qty {
            self.record_reject(RiskCode::MaxOrderSize);
            return RiskDecision::Reduce {
                qty: self.cfg.max_order_qty,
                reason: RiskReason::new(
                    RiskCode::MaxOrderSize,
                    format!(
                        "order qty {} > max {}",
                        order.quantity, self.cfg.max_order_qty
                    ),
                ),
            };
        }

        if let Some(price) = order.price {
            if !mark.is_zero() {
                let deviation = ((price - mark).abs() / mark * Decimal::from(10_000)).as_f64();
                if deviation > self.cfg.max_price_deviation_bps {
                    self.record_reject(RiskCode::MaxPriceDeviation);
                    return RiskDecision::Reject(RiskReason::new(
                        RiskCode::MaxPriceDeviation,
                        format!("price {price} deviates {deviation:.2}bps from mark {mark}"),
                    ));
                }
            }
            let notional = price * order.quantity;
            if notional > self.cfg.max_notional {
                self.record_reject(RiskCode::MaxNotional);
                return RiskDecision::Reject(RiskReason::new(
                    RiskCode::MaxNotional,
                    format!("notional {notional} > max {}", self.cfg.max_notional),
                ));
            }
        }

        // Projected position after this order.
        let inv = self
            .state
            .inventory
            .get(&order.symbol)
            .map(|i| i.net_qty)
            .unwrap_or(Decimal::ZERO);
        let sign = if order.side == lq_types::Side::Bid {
            Decimal::ONE
        } else {
            Decimal::NEGATIVE_ONE
        };
        let projected = inv + sign * order.quantity;
        if projected.abs() > self.cfg.max_position_qty {
            self.record_reject(RiskCode::MaxPosition);
            return RiskDecision::Reject(RiskReason::new(
                RiskCode::MaxPosition,
                format!(
                    "projected position {projected} exceeds max {}",
                    self.cfg.max_position_qty
                ),
            ));
        }

        // Venue exposure.
        let exposure = self
            .state
            .positions
            .iter()
            .filter(|p| p.venue == order.venue && p.symbol == order.symbol)
            .map(|p| p.notional(mark))
            .sum::<Decimal>();
        if exposure + (order.quantity * mark) > self.cfg.max_exposure_per_venue {
            self.record_reject(RiskCode::MaxExposurePerVenue);
            return RiskDecision::Reject(RiskReason::new(
                RiskCode::MaxExposurePerVenue,
                format!(
                    "venue {} exposure would exceed {}",
                    order.venue, self.cfg.max_exposure_per_venue
                ),
            ));
        }

        // Open order count on the venue.
        let open = self
            .state
            .orders
            .iter()
            .filter(|o| {
                o.venue == order.venue && o.symbol == order.symbol && !o.status.is_terminal()
            })
            .count();
        if open as u32 >= self.cfg.max_open_orders {
            self.record_reject(RiskCode::MaxOpenOrders);
            return RiskDecision::Reject(RiskReason::new(
                RiskCode::MaxOpenOrders,
                format!("{open} open orders >= max {}", self.cfg.max_open_orders),
            ));
        }

        // Order rate limiting (sliding 1s window).
        if !self.rate_allowed(now) {
            self.record_reject(RiskCode::MaxOrderRate);
            return RiskDecision::Reject(RiskReason::new(
                RiskCode::MaxOrderRate,
                format!("order rate > {}/s", self.cfg.max_order_rate_per_sec),
            ));
        }

        // Session PnL (realized, tracked by the position manager).
        let session_pnl = self
            .state
            .inventory
            .iter()
            .map(|i| i.realized_pnl)
            .sum::<Decimal>();
        if session_pnl < -self.cfg.max_daily_loss {
            self.set_kill_switch(true, format!("daily loss limit hit: {session_pnl}"));
            *self.halts.lock() += 1;
            self.record_reject(RiskCode::MaxDailyLoss);
            return RiskDecision::Halt(RiskReason::new(
                RiskCode::MaxDailyLoss,
                format!("session PnL {session_pnl} below daily loss limit"),
            ));
        }

        RiskDecision::Allow
    }

    /// Run the market gate and the order gate, returning a capability that is
    /// required to dispatch an order. Uses the wall clock; backtests should
    /// call [`approve_order_at`](Self::approve_order_at) with market time.
    pub fn approve_order(
        &self,
        order: Order,
        market: &MarketState,
    ) -> Result<ApprovedOrder, RiskDecision> {
        self.approve_order_at(order, market, TimestampMs::now())
    }

    /// Capability-producing risk gate.
    ///
    /// Market validation (stale/crossed) is mandatory and runs before the
    /// order-limit checks. A `Reduce` verdict yields a capability for the
    /// reduced quantity; `Reject`/`Halt` yield the reason and no capability.
    pub fn approve_order_at(
        &self,
        mut order: Order,
        market: &MarketState,
        now: TimestampMs,
    ) -> Result<ApprovedOrder, RiskDecision> {
        if let RiskDecision::Reject(reason) | RiskDecision::Halt(reason) =
            self.check_market_at(market, now)
        {
            return Err(RiskDecision::Reject(reason));
        }

        match self.validate_order_at(&order, market.mid, now) {
            RiskDecision::Allow => {
                order.status = OrderStatus::RiskApproved;
                Ok(ApprovedOrder::new(order, market.mid, now))
            }
            RiskDecision::Reduce { qty, .. } => {
                if qty <= lq_types::Qty::ZERO {
                    self.record_reject(RiskCode::MaxOrderSize);
                    return Err(RiskDecision::Reject(RiskReason::new(
                        RiskCode::MaxOrderSize,
                        "reduced quantity is not positive",
                    )));
                }
                order.quantity = qty;
                order.status = OrderStatus::RiskApproved;
                Ok(ApprovedOrder::new(order, market.mid, now))
            }
            other => Err(other),
        }
    }

    /// Check whether a market state is safe to quote against, using the wall
    /// clock to age the snapshot.
    pub fn check_market(&self, state: &MarketState) -> RiskDecision {
        self.check_market_at(state, TimestampMs::now())
    }

    /// Stale/crossed market gate with an explicit "now".
    pub fn check_market_at(&self, state: &MarketState, now: TimestampMs) -> RiskDecision {
        let age_ms = now.as_u64().saturating_sub(state.event_ts.as_u64());
        if state.stale
            || state.regime == lq_core::models::MarketRegime::Stale
            || age_ms > self.cfg.stale_market_ms
        {
            if self.cfg.kill_switch_on_stale {
                self.set_kill_switch(true, format!("market stale for {}", state.symbol));
            }
            self.record_reject(RiskCode::StaleMarket);
            return RiskDecision::Reject(RiskReason::new(
                RiskCode::StaleMarket,
                format!(
                    "market for {} stale (age {age_ms}ms, stale flag {}, regime {:?})",
                    state.symbol, state.stale, state.regime
                ),
            ));
        }

        if state.best_bid > Price::ZERO
            && state.best_ask > Price::ZERO
            && state.best_bid >= state.best_ask
        {
            self.record_reject(RiskCode::CrossedMarket);
            return RiskDecision::Reject(RiskReason::new(
                RiskCode::CrossedMarket,
                format!(
                    "market for {} crossed: bid {} >= ask {}",
                    state.symbol, state.best_bid, state.best_ask
                ),
            ));
        }

        RiskDecision::Allow
    }

    fn rate_allowed(&self, now: TimestampMs) -> bool {
        let mut times = self.order_times.lock();
        while times
            .front()
            .map(|t| now.as_u64() - t.as_u64() >= 1000)
            .unwrap_or(false)
        {
            times.pop_front();
        }
        if times.len() as f64 >= self.cfg.max_order_rate_per_sec {
            return false;
        }
        times.push_back(now);
        true
    }

    /// Reject counts keyed by reason code, sorted by code name. Used by the
    /// control API and backtest diagnostics to explain *why* orders are being
    /// rejected rather than just how many.
    pub fn reject_breakdown(&self) -> Vec<(String, u64)> {
        self.reject_reasons
            .lock()
            .iter()
            .map(|(k, v)| (k.clone(), *v))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lq_core::config::RiskConfig;
    use lq_core::models::{Inventory, Order};
    use lq_types::{Exchange, OrderType, Side, Symbol};
    use rust_decimal_macros::dec;

    fn order(side: Side, price: lq_types::Price, qty: lq_types::Qty) -> Order {
        Order::new(
            Exchange::Paper,
            Symbol("BTC-USDT".into()),
            side,
            OrderType::Limit,
            Some(price),
            qty,
        )
    }

    fn engine(over: Option<RiskConfig>) -> (RiskEngine, EngineState) {
        let state = EngineState::new();
        let cfg = over.unwrap_or_else(|| RiskConfig {
            max_position_qty: dec!(1.0),
            max_order_qty: dec!(0.5),
            max_notional: dec!(10_000),
            max_open_orders: 5,
            max_order_rate_per_sec: 1000.0,
            ..RiskConfig::default()
        });
        let risk = RiskEngine::new(cfg, state.clone());
        (risk, state)
    }

    #[test]
    fn allows_valid_order() {
        let (risk, _) = engine(None);
        let o = order(Side::Bid, dec!(100.0), dec!(0.1));
        assert!(risk.validate_order(&o, dec!(100.0)).is_allow());
    }

    #[test]
    fn rejects_over_max_order_size_with_reduce() {
        let (risk, _) = engine(None);
        let o = order(Side::Bid, dec!(100.0), dec!(0.7));
        match risk.validate_order(&o, dec!(100.0)) {
            RiskDecision::Reduce { qty, reason } => {
                assert_eq!(qty, dec!(0.5));
                assert_eq!(reason.code, RiskCode::MaxOrderSize);
            }
            other => panic!("expected reduce, got {other:?}"),
        }
    }

    #[test]
    fn rejects_above_max_position() {
        let (risk, state) = engine(None);
        state.inventory.insert(
            Symbol("BTC-USDT".into()),
            Inventory {
                symbol: Symbol("BTC-USDT".into()),
                net_qty: dec!(0.9),
                avg_entry: dec!(100.0),
                realized_pnl: dec!(0.0),
                event_ts: TimestampMs(1),
            },
        );
        let o = order(Side::Bid, dec!(100.0), dec!(0.2));
        match risk.validate_order(&o, dec!(100.0)) {
            RiskDecision::Reject(r) => assert_eq!(r.code, RiskCode::MaxPosition),
            other => panic!("expected reject, got {other:?}"),
        }
    }

    #[test]
    fn rejects_price_deviation() {
        let (risk, _) = engine(None);
        let o = order(Side::Bid, dec!(120.0), dec!(0.1));
        match risk.validate_order(&o, dec!(100.0)) {
            RiskDecision::Reject(r) => assert_eq!(r.code, RiskCode::MaxPriceDeviation),
            other => panic!("expected reject, got {other:?}"),
        }
    }

    #[test]
    fn kill_switch_blocks_everything() {
        let (risk, _) = engine(None);
        risk.set_kill_switch(true, "test");
        let o = order(Side::Bid, dec!(100.0), dec!(0.1));
        match risk.validate_order(&o, dec!(100.0)) {
            RiskDecision::Reject(r) => assert_eq!(r.code, RiskCode::KillSwitchEngaged),
            other => panic!("expected reject, got {other:?}"),
        }
    }

    #[test]
    fn reconnecting_venue_rejects_orders() {
        let (risk, _) = engine(Some(RiskConfig {
            kill_switch_on_reconnect: false,
            ..RiskConfig::default()
        }));
        risk.on_venue_reconnecting(Exchange::Paper);
        let o = order(Side::Bid, dec!(100.0), dec!(0.1));
        match risk.validate_order(&o, dec!(100.0)) {
            RiskDecision::Reject(r) => assert_eq!(r.code, RiskCode::VenueReconnecting),
            other => panic!("expected reject, got {other:?}"),
        }
    }

    #[test]
    fn stale_market_rejected() {
        let (risk, _) = engine(Some(RiskConfig {
            kill_switch_on_stale: false,
            ..RiskConfig::default()
        }));
        let mut s = lq_core::models::MarketState {
            venue: Exchange::Paper,
            symbol: Symbol("BTC-USDT".into()),
            event_ts: TimestampMs(1),
            best_bid: dec!(99.0),
            best_ask: dec!(101.0),
            mid: dec!(100.0),
            spread: dec!(2.0),
            spread_bps: 200.0,
            orderbook_imbalance: 0.0,
            microprice: dec!(100.0),
            vwap: dec!(100.0),
            depth_bid: dec!(1.0),
            depth_ask: dec!(1.0),
            num_bid_levels: 10,
            num_ask_levels: 10,
            buy_volume: dec!(0.0),
            sell_volume: dec!(0.0),
            trade_intensity: 0.0,
            realized_volatility: 0.0,
            price_impact_estimate: 0.0,
            regime: lq_core::models::MarketRegime::Stale,
            stale: true,
        };
        s.stale = true;
        match risk.check_market(&s) {
            RiskDecision::Reject(r) => assert_eq!(r.code, RiskCode::StaleMarket),
            other => panic!("expected reject, got {other:?}"),
        }
    }

    #[test]
    fn unknown_symbol_helper() {
        let _: Symbol = "ETH-USDT".parse().unwrap();
    }

    fn market(bid: Price, ask: Price, event_ts: TimestampMs) -> MarketState {
        MarketState {
            venue: Exchange::Paper,
            symbol: Symbol("BTC-USDT".into()),
            event_ts,
            best_bid: bid,
            best_ask: ask,
            mid: (bid + ask) / Decimal::from(2),
            spread: ask - bid,
            spread_bps: 0.0,
            orderbook_imbalance: 0.0,
            microprice: (bid + ask) / Decimal::from(2),
            vwap: (bid + ask) / Decimal::from(2),
            depth_bid: dec!(10.0),
            depth_ask: dec!(10.0),
            num_bid_levels: 10,
            num_ask_levels: 10,
            buy_volume: dec!(0.0),
            sell_volume: dec!(0.0),
            trade_intensity: 0.0,
            realized_volatility: 0.0,
            price_impact_estimate: 0.0,
            regime: lq_core::models::MarketRegime::Normal,
            stale: false,
        }
    }

    #[test]
    fn approve_mints_capability_with_risk_approved_status() {
        let (risk, _) = engine(None);
        let o = order(Side::Bid, dec!(100.0), dec!(0.1));
        let m = market(dec!(99.0), dec!(101.0), TimestampMs(1));
        let approved = risk.approve_order_at(o, &m, TimestampMs(1)).unwrap();
        assert_eq!(approved.order().status, OrderStatus::RiskApproved);
        assert_eq!(approved.order().quantity, dec!(0.1));
        assert_eq!(approved.mark(), dec!(100.0));
    }

    #[test]
    fn approve_reduces_quantity_before_minting_capability() {
        let (risk, _) = engine(None);
        let o = order(Side::Bid, dec!(100.0), dec!(0.7));
        let m = market(dec!(99.0), dec!(101.0), TimestampMs(1));
        let approved = risk.approve_order_at(o, &m, TimestampMs(1)).unwrap();
        assert_eq!(approved.order().quantity, dec!(0.5));
        assert_eq!(approved.order().status, OrderStatus::RiskApproved);
    }

    #[test]
    fn approve_rejects_stale_market() {
        let (risk, _) = engine(Some(RiskConfig {
            kill_switch_on_stale: false,
            stale_market_ms: 100,
            ..RiskConfig::default()
        }));
        let o = order(Side::Bid, dec!(100.0), dec!(0.1));
        let m = market(dec!(99.0), dec!(101.0), TimestampMs(1));
        // 1ms snapshot viewed 1s later is stale.
        match risk.approve_order_at(o, &m, TimestampMs(1_001)) {
            Err(RiskDecision::Reject(r)) => assert_eq!(r.code, RiskCode::StaleMarket),
            other => panic!("expected stale reject, got {other:?}"),
        }
    }

    #[test]
    fn approve_rejects_crossed_market() {
        let (risk, _) = engine(Some(RiskConfig {
            kill_switch_on_stale: false,
            ..RiskConfig::default()
        }));
        let o = order(Side::Bid, dec!(100.0), dec!(0.1));
        let m = market(dec!(101.0), dec!(100.0), TimestampMs(1));
        match risk.approve_order_at(o, &m, TimestampMs(1)) {
            Err(RiskDecision::Reject(r)) => assert_eq!(r.code, RiskCode::CrossedMarket),
            other => panic!("expected crossed reject, got {other:?}"),
        }
    }
}
