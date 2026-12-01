use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use lq_types::{Symbol, TimestampMs};
use serde_json::json;
use solana_pubkey::Pubkey;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use crate::models::{
    NormalizedSolanaEvent, SolanaEventMetadata, SolanaEventPayload, SolanaEventType, SolanaMarket,
    SolanaProtocol,
};

/// RPC client configuration
#[derive(Debug, Clone)]
pub struct RpcConfig {
    pub endpoint: String,
    pub timeout_secs: u64,
    pub commitment: String,
}

impl Default for RpcConfig {
    fn default() -> Self {
        Self {
            endpoint: "https://api.mainnet-beta.solana.com".to_string(),
            timeout_secs: 30,
            commitment: "processed".to_string(),
        }
    }
}

/// RPC-based snapshot client for initial book state.
///
/// Talks JSON-RPC to the configured endpoint over the shared `reqwest` stack
/// (rustls), so the crate does not depend on a native TLS/OpenSSL install.
pub struct RpcSnapshotClient {
    client: reqwest::Client,
    endpoint: String,
    commitment: String,
    request_id: AtomicU64,
}

impl RpcSnapshotClient {
    pub fn new(config: RpcConfig) -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(config.timeout_secs.max(1)))
            .build()
            .unwrap_or_default();
        Self {
            client,
            endpoint: config.endpoint,
            commitment: config.commitment,
            request_id: AtomicU64::new(1),
        }
    }

    /// Fetch order book snapshot for a market
    pub async fn fetch_snapshot(&self, market: &SolanaMarket) -> Result<NormalizedSolanaEvent> {
        let pool_pubkey: Pubkey = market
            .pool_address
            .parse()
            .with_context(|| format!("Invalid Solana pool address '{}'", market.pool_address))?;

        let id = self.request_id.fetch_add(1, Ordering::Relaxed);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": "getAccountInfo",
            "params": [
                pool_pubkey.to_string(),
                { "encoding": "base64", "commitment": self.commitment }
            ]
        });

        let response = self
            .client
            .post(&self.endpoint)
            .json(&payload)
            .send()
            .await
            .with_context(|| format!("RPC request to {} failed", self.endpoint))?
            .error_for_status()
            .with_context(|| format!("RPC endpoint {} returned an error status", self.endpoint))?
            .json::<serde_json::Value>()
            .await
            .context("failed to decode RPC response")?;

        if let Some(error) = response.get("error") {
            bail!("RPC getAccountInfo error: {error}");
        }

        let result = response
            .get("result")
            .ok_or_else(|| anyhow!("RPC response missing result"))?;
        let slot = result
            .pointer("/context/slot")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let account = result
            .get("value")
            .filter(|value| !value.is_null())
            .ok_or_else(|| anyhow!("Account {pool_pubkey} not found"))?;

        let data_b64 = account
            .pointer("/data/0")
            .and_then(|value| value.as_str())
            .ok_or_else(|| anyhow!("RPC account data is not base64 encoded"))?;
        let data = BASE64
            .decode(data_b64)
            .context("invalid base64 account data")?;

        // Parse account data based on protocol
        let (bids, asks) = self.parse_pool_account(&data, market.protocol)?;

        let sequence = 1; // Snapshots always start at sequence 1
        let now = TimestampMs::now();

        Ok(NormalizedSolanaEvent {
            metadata: SolanaEventMetadata {
                slot,
                signature: "rpc_snapshot".to_string(),
                program_id: market.protocol.program_id().to_string(),
                receive_ts: now,
                source_ts: Some(now),
                sequence,
            },
            market: market.clone(),
            event_type: SolanaEventType::OrderBookSnapshot,
            payload: SolanaEventPayload::OrderBookSnapshot { bids, asks },
        })
    }

    /// Fetch multiple account snapshots (for batch initialization)
    pub async fn fetch_multiple(
        &self,
        markets: &[SolanaMarket],
    ) -> Result<Vec<NormalizedSolanaEvent>> {
        let mut events = Vec::with_capacity(markets.len());
        for market in markets {
            match self.fetch_snapshot(market).await {
                Ok(event) => events.push(event),
                Err(e) => {
                    tracing::warn!(market = %market.symbol, error = %e, "Failed to fetch snapshot");
                }
            }
        }
        Ok(events)
    }

    fn parse_pool_account(
        &self,
        _data: &[u8],
        _protocol: SolanaProtocol,
    ) -> Result<(
        Vec<crate::models::OrderBookLevelData>,
        Vec<crate::models::OrderBookLevelData>,
    )> {
        // All parsing requires borsh schemas - return empty for now
        Ok((vec![], vec![]))
    }
}

/// Helper to create a market from pool address
pub fn create_market_from_pool(
    protocol: SolanaProtocol,
    symbol: Symbol,
    pool_address: String,
) -> SolanaMarket {
    SolanaMarket::new(protocol, symbol, pool_address)
}
