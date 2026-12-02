use std::{future::Future, sync::Arc, time::Duration};

use lq_core::bus::EventBus;
use lq_solana_types::{SolanaMarketId, SolanaProgram};
use lq_types::{Side, Symbol, TimestampMs};
use uuid::Uuid;

use crate::{OrderIntent, SolanaExecError, SolanaLiveExecutor};

use super::live::{USDC_MINT, WSOL_MINT};

const LAMPORTS_PER_SOL: u64 = 1_000_000_000;
const DEFAULT_MIN_SOL_RESERVE_LAMPORTS: u64 = 20_000_000;
const DEFAULT_REBALANCE_INTERVAL_SECS: u64 = 60;

#[derive(Debug, Clone)]
pub struct InventoryRebalanceConfig {
    pub target_sol_bps: u16,
    pub trigger_deviation_bps: u16,
    pub max_trade_usdc_micro: u64,
    pub max_daily_trade_usdc_micro: u64,
    pub min_sol_reserve_lamports: u64,
    pub slippage_bps: u16,
    pub interval: Duration,
}

impl InventoryRebalanceConfig {
    pub fn from_env() -> Result<Option<Self>, SolanaExecError> {
        let rebalance_enabled = read_bool("AEGIS_SOLANA_REBALANCE_ENABLED", false)?;
        if !rebalance_enabled {
            return Ok(None);
        }
        if !read_bool("AEGIS_SOLANA_LIVE_EXECUTION", false)? {
            return Err(SolanaExecError::InvalidConfig(
                "AEGIS_SOLANA_REBALANCE_ENABLED requires AEGIS_SOLANA_LIVE_EXECUTION=true".into(),
            ));
        }
        Self::from_risk_settings().map(Some)
    }

    fn from_risk_settings() -> Result<Self, SolanaExecError> {
        let target_sol_bps = required_u16("AEGIS_SOLANA_TARGET_SOL_BPS")?;
        if !(1_000..=9_000).contains(&target_sol_bps) {
            return Err(SolanaExecError::InvalidConfig(
                "AEGIS_SOLANA_TARGET_SOL_BPS must be between 1000 and 9000".into(),
            ));
        }
        let trigger_deviation_bps = required_u16("AEGIS_SOLANA_REBALANCE_DEVIATION_BPS")?;
        if !(1..=5_000).contains(&trigger_deviation_bps) {
            return Err(SolanaExecError::InvalidConfig(
                "AEGIS_SOLANA_REBALANCE_DEVIATION_BPS must be between 1 and 5000".into(),
            ));
        }
        let interval_secs = optional_u64("AEGIS_SOLANA_REBALANCE_INTERVAL_SECS")?
            .unwrap_or(DEFAULT_REBALANCE_INTERVAL_SECS);
        if interval_secs < 30 {
            return Err(SolanaExecError::InvalidConfig(
                "AEGIS_SOLANA_REBALANCE_INTERVAL_SECS must be at least 30".into(),
            ));
        }
        let limits = read_swap_limits()?;

        Ok(Self {
            target_sol_bps,
            trigger_deviation_bps,
            max_trade_usdc_micro: limits.max_trade_usdc_micro,
            max_daily_trade_usdc_micro: limits.max_daily_trade_usdc_micro,
            min_sol_reserve_lamports: limits.min_sol_reserve_lamports,
            slippage_bps: limits.slippage_bps,
            interval: Duration::from_secs(interval_secs),
        })
    }
}

#[derive(Debug, Clone)]
pub struct ManualSwapConfig {
    pub max_trade_usdc_micro: u64,
    pub max_daily_trade_usdc_micro: u64,
    pub min_sol_reserve_lamports: u64,
    pub slippage_bps: u16,
}

impl ManualSwapConfig {
    pub fn from_env() -> Result<Option<Self>, SolanaExecError> {
        if !read_bool("AEGIS_SOLANA_MANUAL_SWAPS_ENABLED", false)? {
            return Ok(None);
        }
        if !read_bool("AEGIS_SOLANA_LIVE_EXECUTION", false)? {
            return Err(SolanaExecError::InvalidConfig(
                "AEGIS_SOLANA_MANUAL_SWAPS_ENABLED requires AEGIS_SOLANA_LIVE_EXECUTION=true"
                    .into(),
            ));
        }
        let limits = read_swap_limits()?;
        Ok(Some(Self {
            max_trade_usdc_micro: limits.max_trade_usdc_micro,
            max_daily_trade_usdc_micro: limits.max_daily_trade_usdc_micro,
            min_sol_reserve_lamports: limits.min_sol_reserve_lamports,
            slippage_bps: limits.slippage_bps,
        }))
    }
}

struct SolanaSwapLimits {
    max_trade_usdc_micro: u64,
    max_daily_trade_usdc_micro: u64,
    min_sol_reserve_lamports: u64,
    slippage_bps: u16,
}

fn read_swap_limits() -> Result<SolanaSwapLimits, SolanaExecError> {
    let max_trade_usdc_micro = required_u64("AEGIS_SOLANA_MAX_TRADE_USDC_MICRO")?;
    let max_daily_trade_usdc_micro = required_u64("AEGIS_SOLANA_MAX_DAILY_TRADE_USDC_MICRO")?;
    if max_daily_trade_usdc_micro < max_trade_usdc_micro
        || max_daily_trade_usdc_micro > i64::MAX as u64
    {
        return Err(SolanaExecError::InvalidConfig(
            "daily trade cap must be at least the per-trade cap and fit in a signed 64-bit integer"
                .into(),
        ));
    }
    let min_sol_reserve_lamports = optional_u64("AEGIS_SOLANA_MIN_SOL_RESERVE_LAMPORTS")?
        .unwrap_or(DEFAULT_MIN_SOL_RESERVE_LAMPORTS);
    let slippage_bps = optional_u16("AEGIS_SOLANA_MAX_SLIPPAGE_BPS")?.unwrap_or(50);
    if !(1..=100).contains(&slippage_bps) {
        return Err(SolanaExecError::InvalidConfig(
            "AEGIS_SOLANA_MAX_SLIPPAGE_BPS must be between 1 and 100".into(),
        ));
    }
    Ok(SolanaSwapLimits {
        max_trade_usdc_micro,
        max_daily_trade_usdc_micro,
        min_sol_reserve_lamports,
        slippage_bps,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InventoryRebalancePlan {
    pub order_id: Uuid,
    pub side: Side,
    pub input_mint: String,
    pub output_mint: String,
    pub input_amount: u64,
    pub notional_usdc_micro: u64,
}

/// SOL/USDC inventory rebalancer. It only plans after the engine has been
/// explicitly started and only emits bounded Jupiter swap intents.
pub struct SolanaInventoryRebalancer {
    executor: Arc<SolanaLiveExecutor>,
    config: InventoryRebalanceConfig,
}

impl SolanaInventoryRebalancer {
    pub fn new(
        executor: impl Into<Arc<SolanaLiveExecutor>>,
        config: InventoryRebalanceConfig,
    ) -> Self {
        Self {
            executor: executor.into(),
            config,
        }
    }

    pub fn config(&self) -> &InventoryRebalanceConfig {
        &self.config
    }

    pub async fn plan(
        &self,
        remaining_daily_budget_usdc_micro: u64,
    ) -> Result<Option<InventoryRebalancePlan>, SolanaExecError> {
        if remaining_daily_budget_usdc_micro == 0 {
            return Ok(None);
        }

        let sol_balance = self.executor.sol_balance_lamports().await?;
        let spendable_sol = sol_balance.saturating_sub(self.config.min_sol_reserve_lamports);
        let usdc_balance = self.executor.token_balance(USDC_MINT).await?;
        let price_per_sol_micro = self
            .executor
            .quote_output(WSOL_MINT, USDC_MINT, LAMPORTS_PER_SOL)
            .await?;
        if price_per_sol_micro == 0 {
            return Err(SolanaExecError::Jupiter(
                "Jupiter returned a zero SOL/USDC quote".into(),
            ));
        }
        plan_from_balances(
            spendable_sol,
            usdc_balance,
            price_per_sol_micro,
            &self.config,
            remaining_daily_budget_usdc_micro,
        )
    }

    pub async fn execute_plan(
        &self,
        plan: &InventoryRebalancePlan,
        bus: &EventBus,
    ) -> Result<(), SolanaExecError> {
        self.execute_plan_with_submit_hook(plan, bus, |_, _| async { Ok(()) })
            .await
    }

    pub async fn execute_plan_with_submit_hook<F, Fut>(
        &self,
        plan: &InventoryRebalancePlan,
        bus: &EventBus,
        before_submit: F,
    ) -> Result<(), SolanaExecError>
    where
        F: FnOnce(Uuid, &str) -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        let quoted_output = self
            .executor
            .quote_output(&plan.input_mint, &plan.output_mint, plan.input_amount)
            .await?;
        let min_output = (u128::from(quoted_output)
            * u128::from(10_000u16.saturating_sub(self.config.slippage_bps))
            / 10_000) as u64;
        if min_output == 0 {
            return Err(SolanaExecError::Jupiter(
                "minimum output rounded to zero".into(),
            ));
        }
        let mut intent = OrderIntent::new(
            SolanaMarketId::new(SolanaProgram::JupiterV6, "jupiter-swap-v2"),
            plan.side,
            plan.input_mint.clone(),
            plan.output_mint.clone(),
            plan.input_amount,
            min_output,
        )
        .with_slippage_bps(u32::from(self.config.slippage_bps))
        .with_ttl_secs(30);
        intent.id = plan.order_id;
        intent.symbol = Symbol(SOL_USDC_SYMBOL.into());
        intent.strategy_name = "solana_inventory_rebalancer".into();
        intent.created_at_ms = TimestampMs::now().as_u64();
        self.executor
            .execute_with_submit_hook(&intent, bus, before_submit)
            .await?;
        Ok(())
    }
}

fn read_bool(name: &'static str, default: bool) -> Result<bool, SolanaExecError> {
    let Some(value) = std::env::var(name)
        .ok()
        .map(|value| value.trim().to_ascii_lowercase())
        .filter(|value| !value.is_empty())
    else {
        return Ok(default);
    };
    match value.as_str() {
        "1" | "true" => Ok(true),
        "0" | "false" => Ok(false),
        _ => Err(SolanaExecError::InvalidConfig(format!(
            "{name} must be true or false"
        ))),
    }
}

fn required_u16(name: &'static str) -> Result<u16, SolanaExecError> {
    optional_u16(name)?.ok_or(SolanaExecError::Credential(name))
}

fn optional_u16(name: &'static str) -> Result<Option<u16>, SolanaExecError> {
    std::env::var(name)
        .ok()
        .map(|value| {
            value
                .trim()
                .parse()
                .map_err(|_| SolanaExecError::InvalidConfig(format!("{name} must be an integer")))
        })
        .transpose()
}

fn required_u64(name: &'static str) -> Result<u64, SolanaExecError> {
    optional_u64(name)?
        .filter(|value| *value > 0)
        .ok_or(SolanaExecError::Credential(name))
}

fn optional_u64(name: &'static str) -> Result<Option<u64>, SolanaExecError> {
    std::env::var(name)
        .ok()
        .map(|value| {
            value
                .trim()
                .parse()
                .map_err(|_| SolanaExecError::InvalidConfig(format!("{name} must be an integer")))
        })
        .transpose()
}

const SOL_USDC_SYMBOL: &str = "SOL-USDC";

fn plan_from_balances(
    spendable_sol: u64,
    usdc_balance: u64,
    price_per_sol_micro: u64,
    config: &InventoryRebalanceConfig,
    remaining_daily_budget_usdc_micro: u64,
) -> Result<Option<InventoryRebalancePlan>, SolanaExecError> {
    let sol_value_u128 =
        u128::from(spendable_sol) * u128::from(price_per_sol_micro) / u128::from(LAMPORTS_PER_SOL);
    let sol_value = u64::try_from(sol_value_u128)
        .map_err(|_| SolanaExecError::InvalidConfig("portfolio value overflow".into()))?;
    let total_value = sol_value
        .checked_add(usdc_balance)
        .ok_or_else(|| SolanaExecError::InvalidConfig("portfolio value overflow".into()))?;
    if total_value == 0 {
        return Ok(None);
    }

    let current_sol_bps = (u128::from(sol_value) * 10_000 / u128::from(total_value)) as u16;
    if current_sol_bps.abs_diff(config.target_sol_bps) < config.trigger_deviation_bps {
        return Ok(None);
    }
    let target_value =
        (u128::from(total_value) * u128::from(config.target_sol_bps) / 10_000) as u64;
    let notional = sol_value
        .abs_diff(target_value)
        .min(config.max_trade_usdc_micro)
        .min(remaining_daily_budget_usdc_micro);
    if notional == 0 {
        return Ok(None);
    }

    if sol_value > target_value {
        let amount =
            (u128::from(spendable_sol) * u128::from(notional) / u128::from(sol_value)) as u64;
        if amount == 0 {
            return Ok(None);
        }
        Ok(Some(InventoryRebalancePlan {
            order_id: Uuid::new_v4(),
            side: Side::Ask,
            input_mint: WSOL_MINT.into(),
            output_mint: USDC_MINT.into(),
            input_amount: amount.min(spendable_sol),
            notional_usdc_micro: notional,
        }))
    } else {
        let amount = notional.min(usdc_balance);
        if amount == 0 {
            return Ok(None);
        }
        Ok(Some(InventoryRebalancePlan {
            order_id: Uuid::new_v4(),
            side: Side::Bid,
            input_mint: USDC_MINT.into(),
            output_mint: WSOL_MINT.into(),
            input_amount: amount,
            notional_usdc_micro: amount,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> InventoryRebalanceConfig {
        InventoryRebalanceConfig {
            target_sol_bps: 5_000,
            trigger_deviation_bps: 100,
            max_trade_usdc_micro: 10_000_000,
            max_daily_trade_usdc_micro: 50_000_000,
            min_sol_reserve_lamports: 20_000_000,
            slippage_bps: 50,
            interval: Duration::from_secs(60),
        }
    }

    #[test]
    fn inventory_planning_is_bounded_and_directional() {
        let cfg = config();
        let price_per_sol_micro = 100_000_000u64;
        let sell = plan_from_balances(
            LAMPORTS_PER_SOL,
            25_000_000,
            price_per_sol_micro,
            &cfg,
            50_000_000,
        )
        .unwrap()
        .unwrap();
        assert_eq!(sell.side, Side::Ask);
        assert_eq!(sell.notional_usdc_micro, 10_000_000);
        assert!(sell.input_amount <= LAMPORTS_PER_SOL);

        let buy = plan_from_balances(
            LAMPORTS_PER_SOL / 4,
            75_000_000,
            price_per_sol_micro,
            &cfg,
            50_000_000,
        )
        .unwrap()
        .unwrap();
        assert_eq!(buy.side, Side::Bid);
        assert_eq!(buy.input_amount, 10_000_000);
        assert!(
            plan_from_balances(LAMPORTS_PER_SOL, 25_000_000, price_per_sol_micro, &cfg, 0,)
                .unwrap()
                .is_none()
        );
    }
}
