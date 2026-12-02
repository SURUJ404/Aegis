//! Paper trading loop: market state → strategy → signed Gateway orders.
//!
//! The runner mirrors the in-process backtest's quote lifecycle: on a new quote
//! it cancels the previous resting orders before placing the replacement legs.
//! It never touches a venue adapter; the Gateway and deterministic sequencer
//! are the terminal write path.

use std::collections::BTreeMap;

use lq_core::models::{Inventory, MarketState};
use lq_sequencer::MarketId;
use lq_types::Side;
use uuid::Uuid;

use crate::client::{GatewayClient, SubmitOutcome};
use crate::planner::{PlannedAction, QuotePlanner};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunnerStats {
    pub ticks: u64,
    pub planned_orders: u64,
    pub accepted: u64,
    pub duplicate: u64,
    pub stale: u64,
    pub rejected: u64,
    pub retryable: u64,
    pub cancelled: u64,
}

#[derive(Debug, Clone)]
pub struct TickReport {
    pub action: PlannedAction,
    pub planned_orders: usize,
    pub outcomes: Vec<SubmitOutcome>,
    pub live_orders: usize,
}

pub struct MmRunner {
    planner: QuotePlanner,
    client: GatewayClient,
    market: MarketId,
    live: BTreeMap<Uuid, Side>,
    stats: RunnerStats,
}

impl MmRunner {
    pub fn new(planner: QuotePlanner, client: GatewayClient) -> Self {
        let market = planner.market().clone();
        Self {
            planner,
            client,
            market,
            live: BTreeMap::new(),
            stats: RunnerStats::default(),
        }
    }

    pub fn client(&self) -> &GatewayClient {
        &self.client
    }

    pub fn client_mut(&mut self) -> &mut GatewayClient {
        &mut self.client
    }

    pub fn planner(&self) -> &QuotePlanner {
        &self.planner
    }

    pub fn stats(&self) -> &RunnerStats {
        &self.stats
    }

    pub fn live_orders(&self) -> &BTreeMap<Uuid, Side> {
        &self.live
    }

    /// Process one market-state update. `inventory` is the strategy's own view
    /// of exposure; the Gateway/state machine remains the authority on margin.
    pub async fn on_market_state(
        &mut self,
        state: &MarketState,
        inventory: Option<&Inventory>,
    ) -> TickReport {
        self.stats.ticks += 1;
        let action = self.planner.plan(state, inventory, true, false);
        let planned = action.orders();
        let planned_count = planned.len();
        self.stats.planned_orders += planned_count as u64;

        let mut outcomes = Vec::new();

        match &action {
            PlannedAction::Hold => {}
            PlannedAction::StandDown { .. } => {
                self.cancel_live(&mut outcomes).await;
            }
            PlannedAction::Quotes { .. } => {
                self.cancel_live(&mut outcomes).await;
                for order in planned {
                    let outcome = self.client.place(self.market.clone(), order.clone()).await;
                    match &outcome {
                        SubmitOutcome::Accepted { .. } => {
                            self.stats.accepted += 1;
                            self.live.insert(order.order_id, order.side);
                        }
                        SubmitOutcome::Duplicate { .. } => self.stats.duplicate += 1,
                        SubmitOutcome::Stale { .. } => self.stats.stale += 1,
                        SubmitOutcome::Rejected { .. } => self.stats.rejected += 1,
                        SubmitOutcome::Retryable { .. } => self.stats.retryable += 1,
                    }
                    outcomes.push(outcome);
                }
            }
        }

        TickReport {
            action,
            planned_orders: planned_count,
            outcomes,
            live_orders: self.live.len(),
        }
    }

    async fn cancel_live(&mut self, outcomes: &mut Vec<SubmitOutcome>) {
        let ids: Vec<Uuid> = self.live.keys().copied().collect();
        for id in ids {
            let outcome = self.client.cancel(self.market.clone(), id).await;
            match &outcome {
                SubmitOutcome::Accepted { .. } | SubmitOutcome::Duplicate { .. } => {
                    self.live.remove(&id);
                    self.stats.cancelled += 1;
                }
                SubmitOutcome::Rejected { .. } => {
                    // The state machine may have already closed the order
                    // (filled/expired); stop tracking it.
                    self.live.remove(&id);
                    self.stats.rejected += 1;
                }
                SubmitOutcome::Stale { .. } => self.stats.stale += 1,
                SubmitOutcome::Retryable { .. } => self.stats.retryable += 1,
            }
            outcomes.push(outcome);
        }
    }
}
