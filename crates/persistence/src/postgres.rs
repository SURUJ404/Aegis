//! PostgreSQL durable store.

use lq_core::event::{ExecutionEvent, MarketEvent};
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

use crate::store::{ExecutionStore, MarketDataStore, StoreError};

/// A PostgreSQL-backed store for market and execution data.
#[derive(Clone)]
pub struct PostgresStore {
    pool: sqlx::PgPool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SolanaAttemptOutcome {
    Succeeded,
    Rejected,
    Unknown,
}

impl SolanaAttemptOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Succeeded => "succeeded",
            Self::Rejected => "rejected",
            Self::Unknown => "unknown",
        }
    }
}

impl PostgresStore {
    /// Connect to the database.
    pub async fn connect(url: &str) -> Result<Self, StoreError> {
        let pool = PgPoolOptions::new().max_connections(5).connect(url).await?;
        Ok(Self { pool })
    }

    /// Create the schema if it does not exist.
    pub async fn migrate(&self) -> Result<(), StoreError> {
        sqlx::raw_sql(
            r#"
            CREATE TABLE IF NOT EXISTS market_data (
                id       BIGSERIAL PRIMARY KEY,
                venue    TEXT NOT NULL,
                symbol   TEXT NOT NULL,
                kind     TEXT NOT NULL,
                seq      BIGINT NOT NULL DEFAULT 0,
                ts       BIGINT NOT NULL,
                payload  TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS executions (
                execution_id UUID PRIMARY KEY,
                order_id     UUID NOT NULL,
                venue        TEXT NOT NULL,
                symbol       TEXT NOT NULL,
                exec_type    TEXT NOT NULL,
                price        NUMERIC NOT NULL,
                qty          NUMERIC NOT NULL,
                fee          NUMERIC NOT NULL,
                fee_currency TEXT NOT NULL,
                exchange_ts  BIGINT NOT NULL,
                event_ts     BIGINT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS order_events (
                id       BIGSERIAL PRIMARY KEY,
                order_id UUID NOT NULL,
                venue    TEXT NOT NULL,
                kind     TEXT NOT NULL,
                ts       BIGINT NOT NULL
            );
            CREATE INDEX IF NOT EXISTS market_data_venue_symbol_ts
                ON market_data (venue, symbol, ts);
            CREATE TABLE IF NOT EXISTS solana_daily_risk_budget (
                budget_day DATE PRIMARY KEY,
                reserved_usdc_micro BIGINT NOT NULL CHECK (reserved_usdc_micro >= 0)
            );
            CREATE TABLE IF NOT EXISTS solana_execution_attempts (
                order_id UUID PRIMARY KEY,
                budget_day DATE NOT NULL,
                reserved_usdc_micro BIGINT NOT NULL CHECK (reserved_usdc_micro > 0),
                status TEXT NOT NULL CHECK (status IN ('pending', 'succeeded', 'rejected', 'unknown', 'reconciled')),
                signature TEXT,
                created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
                resolved_at TIMESTAMPTZ
            );
            CREATE INDEX IF NOT EXISTS solana_execution_attempts_unresolved
                ON solana_execution_attempts (created_at)
                WHERE status IN ('pending', 'unknown');
            "#,
        )
        .execute(&self.pool)
        .await?;
        Ok(())
    }

    /// Atomically reserve the daily SOL/USDC notional budget before a
    /// transaction is signed. Reservations are intentionally not refunded on
    /// failures, so uncertain outcomes cannot exceed the configured cap.
    pub async fn reserve_solana_daily_budget(
        &self,
        order_id: Uuid,
        amount_usdc_micro: u64,
        max_daily_usdc_micro: u64,
    ) -> Result<bool, StoreError> {
        if amount_usdc_micro == 0
            || amount_usdc_micro > max_daily_usdc_micro
            || max_daily_usdc_micro > i64::MAX as u64
        {
            return Ok(false);
        }
        let amount = amount_usdc_micro as i64;
        let max_daily = max_daily_usdc_micro as i64;
        let day = chrono::Utc::now().date_naive();
        let mut transaction = self.pool.begin().await?;
        sqlx::query(
            r#"
            INSERT INTO solana_daily_risk_budget (budget_day, reserved_usdc_micro)
            VALUES ($1, 0)
            ON CONFLICT (budget_day) DO NOTHING
            "#,
        )
        .bind(day)
        .execute(&mut *transaction)
        .await?;
        let reserved = sqlx::query(
            r#"
            UPDATE solana_daily_risk_budget
            SET reserved_usdc_micro = reserved_usdc_micro + $2
            WHERE budget_day = $1 AND reserved_usdc_micro <= $3 - $2
            RETURNING reserved_usdc_micro
            "#,
        )
        .bind(day)
        .bind(amount)
        .bind(max_daily)
        .fetch_optional(&mut *transaction)
        .await?;
        if reserved.is_none() {
            transaction.rollback().await?;
            return Ok(false);
        }
        sqlx::query(
            r#"
            INSERT INTO solana_execution_attempts
                (order_id, budget_day, reserved_usdc_micro, status)
            VALUES ($1, $2, $3, 'pending')
            "#,
        )
        .bind(order_id)
        .bind(day)
        .bind(amount)
        .execute(&mut *transaction)
        .await?;
        transaction.commit().await?;
        Ok(true)
    }

    pub async fn mark_solana_execution_attempt(
        &self,
        order_id: Uuid,
        outcome: SolanaAttemptOutcome,
        signature: Option<&str>,
    ) -> Result<(), StoreError> {
        let status = outcome.as_str();
        let resolved = outcome != SolanaAttemptOutcome::Unknown;
        let updated = sqlx::query(
            r#"
            UPDATE solana_execution_attempts
            SET status = $2,
                signature = COALESCE($3, signature),
                resolved_at = CASE WHEN $4 THEN NOW() ELSE NULL END
            WHERE order_id = $1
            "#,
        )
        .bind(order_id)
        .bind(status)
        .bind(signature)
        .bind(resolved)
        .execute(&self.pool)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(StoreError::SolanaAttemptNotFound(order_id));
        }
        Ok(())
    }

    pub async fn record_solana_execution_signature(
        &self,
        order_id: Uuid,
        signature: &str,
    ) -> Result<(), StoreError> {
        let updated = sqlx::query(
            r#"
            UPDATE solana_execution_attempts
            SET signature = $2
            WHERE order_id = $1 AND status = 'pending' AND signature IS NULL
            "#,
        )
        .bind(order_id)
        .bind(signature)
        .execute(&self.pool)
        .await?;
        if updated.rows_affected() != 1 {
            return Err(StoreError::SolanaAttemptStateConflict(order_id));
        }
        Ok(())
    }

    pub async fn has_unresolved_solana_execution_attempts(&self) -> Result<bool, StoreError> {
        Ok(sqlx::query_scalar(
            "SELECT EXISTS (SELECT 1 FROM solana_execution_attempts WHERE status IN ('pending', 'unknown'))",
        )
        .fetch_one(&self.pool)
        .await
        ?)
    }

    pub async fn reconcile_solana_execution_attempt(
        &self,
        order_id: Uuid,
        signature: &str,
    ) -> Result<bool, StoreError> {
        let result = sqlx::query(
            r#"
            UPDATE solana_execution_attempts
            SET status = 'reconciled', resolved_at = NOW()
            WHERE order_id = $1 AND signature = $2 AND status IN ('pending', 'unknown')
            "#,
        )
        .bind(order_id)
        .bind(signature)
        .execute(&self.pool)
        .await?;
        Ok(result.rows_affected() == 1)
    }

    pub async fn solana_daily_budget_remaining(
        &self,
        max_daily_usdc_micro: u64,
    ) -> Result<u64, StoreError> {
        let day = chrono::Utc::now().date_naive();
        let reserved: Option<i64> = sqlx::query_scalar(
            "SELECT reserved_usdc_micro FROM solana_daily_risk_budget WHERE budget_day = $1",
        )
        .bind(day)
        .fetch_optional(&self.pool)
        .await?;
        let reserved = reserved.unwrap_or_default().max(0) as u64;
        Ok(max_daily_usdc_micro.saturating_sub(reserved))
    }
}

#[async_trait::async_trait]
impl MarketDataStore for PostgresStore {
    async fn save_market_event(&self, event: &MarketEvent) -> Result<(), StoreError> {
        let (venue, symbol, seq, ts, payload) = match event {
            MarketEvent::Snapshot(s) => (
                s.venue.to_string(),
                s.symbol.as_str().to_string(),
                s.sequence as i64,
                s.event_ts.as_u64() as i64,
                serde_json::to_string(s)?,
            ),
            MarketEvent::Delta(d) => (
                d.venue.to_string(),
                d.symbol.as_str().to_string(),
                d.sequence as i64,
                d.event_ts.as_u64() as i64,
                serde_json::to_string(d)?,
            ),
            MarketEvent::Trade(t) => (
                t.venue.to_string(),
                t.symbol.as_str().to_string(),
                0,
                t.event_ts.as_u64() as i64,
                serde_json::to_string(t)?,
            ),
            MarketEvent::Tick(t) => (
                t.venue.to_string(),
                t.symbol.as_str().to_string(),
                0,
                t.event_ts.as_u64() as i64,
                serde_json::to_string(t)?,
            ),
            MarketEvent::Status {
                venue,
                symbol,
                status,
                ts,
            } => {
                let payload = serde_json::json!({
                    "venue": venue,
                    "symbol": symbol.as_str(),
                    "status": format!("{status:?}"),
                    "ts": ts.as_u64(),
                });
                (
                    venue.to_string(),
                    symbol.as_str().to_string(),
                    0,
                    ts.as_u64() as i64,
                    payload.to_string(),
                )
            }
        };
        let _ = seq;

        sqlx::query(
            "INSERT INTO market_data (venue, symbol, kind, seq, ts, payload) VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(venue)
        .bind(symbol)
        .bind(kind_str(event))
        .bind(seq)
        .bind(ts)
        .bind(payload)
        .execute(&self.pool)
        .await?;
        Ok(())
    }
}

fn kind_str(event: &MarketEvent) -> &'static str {
    match event {
        MarketEvent::Snapshot(_) => "snapshot",
        MarketEvent::Delta(_) => "delta",
        MarketEvent::Trade(_) => "trade",
        MarketEvent::Tick(_) => "tick",
        MarketEvent::Status { .. } => "status",
    }
}

#[async_trait::async_trait]
impl ExecutionStore for PostgresStore {
    async fn save_execution_event(&self, event: &ExecutionEvent) -> Result<(), StoreError> {
        match event {
            ExecutionEvent::Fill(fill) => {
                sqlx::query(
                    r#"
                    INSERT INTO executions
                        (execution_id, order_id, venue, symbol, exec_type, price, qty, fee,
                         fee_currency, exchange_ts, event_ts)
                    VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
                    "#,
                )
                .bind(fill.execution_id)
                .bind(fill.order_id)
                .bind(fill.venue.to_string())
                .bind(fill.symbol.as_str())
                .bind("fill")
                .bind(fill.price)
                .bind(fill.qty)
                .bind(fill.fee)
                .bind(&fill.fee_currency)
                .bind(fill.exchange_ts.as_u64() as i64)
                .bind(fill.event_ts.as_u64() as i64)
                .execute(&self.pool)
                .await?;
            }
            other => {
                let ts = match other {
                    ExecutionEvent::New { ts, .. }
                    | ExecutionEvent::Acknowledged { ts, .. }
                    | ExecutionEvent::CancelRequested { ts, .. }
                    | ExecutionEvent::Cancelled { ts, .. }
                    | ExecutionEvent::Rejected { ts, .. }
                    | ExecutionEvent::Expired { ts, .. } => *ts,
                    ExecutionEvent::Fill(f) => f.event_ts,
                    ExecutionEvent::Trade { ts, .. } => *ts,
                };
                sqlx::query(
                    "INSERT INTO order_events (order_id, venue, kind, ts) VALUES ($1, $2, $3, $4)",
                )
                .bind(other.order_id().unwrap_or_default())
                .bind(other.venue().to_string())
                .bind(execution_kind(other))
                .bind(ts.as_u64() as i64)
                .execute(&self.pool)
                .await?;
            }
        }
        Ok(())
    }
}

fn execution_kind(event: &ExecutionEvent) -> &'static str {
    match event {
        ExecutionEvent::New { .. } => "new",
        ExecutionEvent::Acknowledged { .. } => "acknowledged",
        ExecutionEvent::Fill(_) => "fill",
        ExecutionEvent::CancelRequested { .. } => "cancel_requested",
        ExecutionEvent::Cancelled { .. } => "cancelled",
        ExecutionEvent::Rejected { .. } => "rejected",
        ExecutionEvent::Expired { .. } => "expired",
        ExecutionEvent::Trade { .. } => "trade",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lq_core::models::{OrderBookDelta, OrderBookSnapshot, Trade};
    use lq_types::{Exchange, Side, Symbol, TimestampMs};
    use rust_decimal_macros::dec;

    #[test]
    fn sql_binds_serialize_events() {
        let d = OrderBookDelta {
            venue: Exchange::Paper,
            symbol: Symbol("BTC-USDT".into()),
            sequence: 1,
            event_ts: TimestampMs(1),
            exchange_ts: TimestampMs(1),
            changes: vec![lq_core::models::LevelChange {
                side: Side::Bid,
                price: dec!(100),
                qty: dec!(1),
            }],
            clear: false,
        };
        let s = OrderBookSnapshot {
            venue: Exchange::Paper,
            symbol: Symbol("BTC-USDT".into()),
            sequence: 1,
            event_ts: TimestampMs(1),
            exchange_ts: TimestampMs(1),
            bids: vec![],
            asks: vec![],
        };
        let t = Trade {
            venue: Exchange::Paper,
            symbol: Symbol("BTC-USDT".into()),
            price: dec!(100),
            qty: dec!(0.1),
            aggressor: Side::Bid,
            event_ts: TimestampMs(1),
            exchange_ts: TimestampMs(1),
        };
        assert_eq!(kind_str(&MarketEvent::Delta(d.clone())), "delta");
        assert_eq!(kind_str(&MarketEvent::Snapshot(s.clone())), "snapshot");
        assert_eq!(kind_str(&MarketEvent::Trade(t.clone())), "trade");
        assert!(serde_json::to_string(&d).is_ok());
        assert!(serde_json::to_string(&s).is_ok());
        assert!(serde_json::to_string(&t).is_ok());
    }

    #[test]
    fn execution_kind_names() {
        let e = ExecutionEvent::Cancelled {
            order_id: uuid::Uuid::new_v4(),
            venue: Exchange::Paper,
            ts: TimestampMs(1),
        };
        assert_eq!(execution_kind(&e), "cancelled");
    }
}
