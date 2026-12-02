//! Deterministic quote planning for the external client.
//!
//! The planner owns the *same* [`MarketMakingStrategy`] the in-process demo
//! and backtest use. It translates a strategy decision into concrete Gateway
//! commands and assigns deterministic order ids, so replaying the same market
//! states with the same seed produces the same orders. The strategy itself
//! still uses `f64` only for analytics; money fields below are `Decimal`.

use lq_core::models::{Inventory, MarketState, StrategyDecision};
use lq_gateway::GatewayCommand;
use lq_sequencer::{MarketId, PlaceOrderCmd};
use lq_strategy::{MarketMakingStrategy, Strategy, StrategyContext};
use lq_types::{OrderType, Side, TimeInForce};
use uuid::Uuid;

/// What the client should do after one market-state update.
#[derive(Debug, Clone)]
pub enum PlannedAction {
    /// Replace the resting quote with these legs.
    Quotes {
        bid: Option<Box<PlaceOrderCmd>>,
        ask: Option<Box<PlaceOrderCmd>>,
    },
    /// Keep resting orders untouched.
    Hold,
    /// Pull all resting orders and stand aside.
    StandDown { reason: String },
}

impl PlannedAction {
    pub fn orders(&self) -> Vec<PlaceOrderCmd> {
        match self {
            Self::Quotes { bid, ask } => bid
                .iter()
                .chain(ask.iter())
                .map(|order| order.as_ref().clone())
                .collect(),
            Self::Hold | Self::StandDown { .. } => Vec::new(),
        }
    }
}

/// A deterministic id generator. The seed is a *session* identity: two paper
/// runs with the same seed and the same strategy calls produce the same ids.
#[derive(Debug, Clone)]
pub struct DeterministicIds {
    seed: u128,
    counter: u64,
}

impl DeterministicIds {
    pub fn new(seed: u128) -> Self {
        Self { seed, counter: 0 }
    }

    pub fn next_id(&mut self) -> Uuid {
        self.counter = self.counter.wrapping_add(1);
        let mixed = self
            .seed
            .wrapping_add(u128::from(self.counter).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        // A nil id is rejected by the Gateway, so force a non-zero high bit.
        Uuid::from_u128(mixed | (1u128 << 127))
    }

    pub fn generation(&self) -> u64 {
        self.counter
    }
}

pub struct QuotePlanner {
    market: MarketId,
    client_id: String,
    subaccount: u64,
    strategy: MarketMakingStrategy,
    ids: DeterministicIds,
}

impl std::fmt::Debug for QuotePlanner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuotePlanner")
            .field("market", &self.market)
            .field("client_id", &self.client_id)
            .field("subaccount", &self.subaccount)
            .field("generation", &self.ids.generation())
            .finish_non_exhaustive()
    }
}

impl QuotePlanner {
    pub fn new(
        market: MarketId,
        client_id: impl Into<String>,
        subaccount: u64,
        strategy: MarketMakingStrategy,
        seed: u128,
    ) -> Self {
        Self {
            market,
            client_id: client_id.into(),
            subaccount,
            strategy,
            ids: DeterministicIds::new(seed),
        }
    }

    pub fn market(&self) -> &MarketId {
        &self.market
    }

    pub fn generation(&self) -> u64 {
        self.ids.generation()
    }

    /// Run the strategy and return both its raw decision (for parity checks)
    /// and the concrete client action.
    pub fn plan_with_decision(
        &mut self,
        market: &MarketState,
        inventory: Option<&Inventory>,
        running: bool,
        halted: bool,
    ) -> (StrategyDecision, PlannedAction) {
        let decision = self.strategy.on_market_state(&StrategyContext {
            inventory: inventory.cloned(),
            position: None,
            halted,
            running,
            now: market.event_ts,
            market,
        });
        let action = self.translate(&decision);
        (decision, action)
    }

    pub fn plan(
        &mut self,
        market: &MarketState,
        inventory: Option<&Inventory>,
        running: bool,
        halted: bool,
    ) -> PlannedAction {
        self.plan_with_decision(market, inventory, running, halted)
            .1
    }

    fn translate(&mut self, decision: &StrategyDecision) -> PlannedAction {
        match decision {
            StrategyDecision::Quote(intent) => PlannedAction::Quotes {
                bid: intent
                    .bid
                    .map(|leg| Box::new(self.order(Side::Bid, leg.price, leg.qty))),
                ask: intent
                    .ask
                    .map(|leg| Box::new(self.order(Side::Ask, leg.price, leg.qty))),
            },
            StrategyDecision::StandDown { reason } => PlannedAction::StandDown {
                reason: reason.clone(),
            },
            // A market-making client never sends one-shot market orders; treat
            // them as a deliberate stand-down rather than silently executing.
            StrategyDecision::MarketOrder(sig) => PlannedAction::StandDown {
                reason: format!("unsupported market order from {}", sig.reason),
            },
            StrategyDecision::Hold => PlannedAction::Hold,
        }
    }

    fn order(&mut self, side: Side, price: lq_types::Price, qty: lq_types::Qty) -> PlaceOrderCmd {
        let order_id = self.ids.next_id();
        let generation = self.ids.generation();
        PlaceOrderCmd {
            order_id,
            client_order_id: format!("mm-{generation}"),
            side,
            order_type: OrderType::Limit,
            price: Some(price),
            quantity: qty,
            time_in_force: TimeInForce::Gtc,
            owner: self.client_id.clone(),
            stp: lq_sequencer::StpPolicy::None,
            expiration_ms: None,
            subaccount: Some(self.subaccount),
            reduce_only: false,
        }
    }

    pub fn place_command(order: PlaceOrderCmd) -> GatewayCommand {
        GatewayCommand::Place { order }
    }
}
