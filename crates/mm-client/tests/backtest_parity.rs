//! Deterministic parity between the in-process backtest and the external
//! market-making client.
//!
//! The backtest records every strategy input/output. We replay those exact
//! inputs through a fresh [`QuotePlanner`] (the external client's decision
//! stage) and require the same decision, the same quote legs, and — across two
//! independent planner runs — the exact same deterministic order ids/prices.

use lq_backtest::{BacktestConfig, BacktestRunner};
use lq_core::config::{MarketMakingConfig, PaperSimConfig};
use lq_core::event::MarketEvent;
use lq_core::models::StrategyDecision;
use lq_exchange::spec::InstrumentSpec;
use lq_mm_client::QuotePlanner;
use lq_simulator::market_gen::{SyntheticDataConfig, SyntheticMarketData};
use lq_strategy::MarketMakingStrategy;
use lq_types::{Exchange, Symbol, TimestampMs};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

fn symbol() -> Symbol {
    "BTC-USDT".parse().unwrap()
}

fn mm_config() -> MarketMakingConfig {
    MarketMakingConfig {
        quote_qty: dec!(0.1),
        half_spread_bps: 5.0,
        vol_scale_half_spread: false,
        quote_refresh_ms: 300,
        ..MarketMakingConfig::default()
    }
}

fn backtest_config() -> BacktestConfig {
    BacktestConfig {
        venue: Exchange::Paper,
        symbol: symbol(),
        spec: InstrumentSpec::new(dec!(0.1), dec!(0.01)),
        paper: PaperSimConfig {
            fill_fraction: 1.0,
            queue_position: 1.0,
            partial_fill_prob: 0.0,
            reject_prob: 0.0,
            fee_rate_bps: 2.5,
            maker_rebate_bps: 0.5,
            ..PaperSimConfig::default()
        },
        mm: mm_config(),
        seed: 7,
        ..BacktestConfig::default()
    }
}

fn synth_events(count: u64, seed: u64) -> Vec<MarketEvent> {
    let spec = InstrumentSpec::new(dec!(0.1), dec!(0.01));
    let mut gen = SyntheticMarketData::new(
        Exchange::Paper,
        symbol(),
        spec,
        SyntheticDataConfig {
            start_price: dec!(100.0),
            seed,
            ..SyntheticDataConfig::default()
        },
    );
    let start = TimestampMs(1_700_000_000_000);
    let mut events = vec![gen.initial_snapshot(start)];
    for i in 1..count {
        events.extend(gen.next_events(TimestampMs(start.as_u64() + i * 100)));
    }
    events
}

fn planner() -> QuotePlanner {
    QuotePlanner::new(
        lq_sequencer::MarketId::new(Exchange::Paper, symbol()),
        "mm-1",
        1,
        MarketMakingStrategy::new(symbol(), Exchange::Paper, mm_config()),
        0x5EED_0000_0000_0001,
    )
}

#[derive(Debug, PartialEq)]
struct OrderView {
    id: u128,
    side: String,
    price: Decimal,
    qty: Decimal,
    client_order_id: String,
}

fn view(action: &lq_mm_client::PlannedAction) -> Vec<OrderView> {
    action
        .orders()
        .into_iter()
        .map(|o| OrderView {
            id: o.order_id.as_u128(),
            side: format!("{:?}", o.side),
            price: o.price.expect("limit quote has a price"),
            qty: o.quantity,
            client_order_id: o.client_order_id,
        })
        .collect()
}

fn assert_decision_eq(expected: &StrategyDecision, actual: &StrategyDecision) {
    match (expected, actual) {
        (StrategyDecision::Quote(a), StrategyDecision::Quote(b)) => {
            assert_eq!(a.symbol, b.symbol);
            assert_eq!(a.venue, b.venue);
            assert_eq!(a.strategy, b.strategy);
            assert_eq!(a.reason, b.reason, "quote reason differs");
            assert_eq!(a.ts, b.ts);
            match (a.bid, b.bid) {
                (Some(x), Some(y)) => {
                    assert_eq!(x.price, y.price);
                    assert_eq!(x.qty, y.qty);
                }
                (None, None) => {}
                (x, y) => panic!("bid leg differs: {x:?} vs {y:?}"),
            }
            match (a.ask, b.ask) {
                (Some(x), Some(y)) => {
                    assert_eq!(x.price, y.price);
                    assert_eq!(x.qty, y.qty);
                }
                (None, None) => {}
                (x, y) => panic!("ask leg differs: {x:?} vs {y:?}"),
            }
        }
        (StrategyDecision::StandDown { reason: a }, StrategyDecision::StandDown { reason: b }) => {
            assert_eq!(a, b)
        }
        (StrategyDecision::Hold, StrategyDecision::Hold) => {}
        (a, b) => panic!("decision kind differs: {a:?} vs {b:?}"),
    }
}

#[test]
fn external_client_matches_backtest_decisions_and_is_deterministic() {
    let events = synth_events(400, 13);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let observations = rt.block_on(async {
        let mut runner = BacktestRunner::new(backtest_config());
        runner.enable_observation(true);
        let _ = runner.run_async(&events).await;
        runner.observations().to_vec()
    });
    assert!(
        observations
            .iter()
            .any(|o| matches!(o.decision, StrategyDecision::Quote(_))),
        "backtest produced no quotes to compare"
    );

    let mut first = planner();
    let mut second = planner();
    let mut first_orders = Vec::new();
    let mut second_orders = Vec::new();
    let mut quote_legs = 0usize;

    for obs in &observations {
        let (decision, action) =
            first.plan_with_decision(&obs.market, obs.inventory.as_ref(), obs.running, obs.halted);
        assert_decision_eq(&obs.decision, &decision);
        let orders = view(&action);
        quote_legs += orders.len();
        first_orders.push(orders);

        let (decision2, action2) =
            second.plan_with_decision(&obs.market, obs.inventory.as_ref(), obs.running, obs.halted);
        assert_decision_eq(&decision, &decision2);
        second_orders.push(view(&action2));
    }

    assert!(quote_legs > 0, "planner produced no orders");
    assert_eq!(
        first_orders, second_orders,
        "two runs with the same seed must produce identical orders"
    );
}
