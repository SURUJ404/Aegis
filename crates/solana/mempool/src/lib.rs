use std::collections::VecDeque;
use std::env;
use std::sync::Arc;
#[cfg(unix)]
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::RwLock;
use serde::Serialize;

mod geyser;

pub use geyser::run_transaction_feed;

const MAX_TRANSACTIONS: usize = 100;

#[derive(Clone)]
pub struct SolanaMempool {
    inner: Arc<RwLock<MempoolState>>,
}

impl Default for SolanaMempool {
    fn default() -> Self {
        Self {
            inner: Arc::new(RwLock::new(MempoolState::default())),
        }
    }
}

#[derive(Default)]
struct MempoolState {
    configured: bool,
    connected: bool,
    token_configured: bool,
    status: FeedStatus,
    latest_slot: Option<u64>,
    observed_count: u64,
    program_filters: Vec<String>,
    last_error: Option<String>,
    transactions: VecDeque<ObservedTransaction>,
}

#[derive(Default, Clone, Copy)]
enum FeedStatus {
    #[default]
    NotConfigured,
    Connecting,
    Live,
    Reconnecting,
}

impl FeedStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::NotConfigured => "not_configured",
            Self::Connecting => "connecting",
            Self::Live => "live",
            Self::Reconnecting => "reconnecting",
        }
    }
}

#[derive(Clone)]
pub struct SolanaGeyserConfig {
    pub endpoint: String,
    pub token: Option<String>,
    pub program_filters: Vec<String>,
}

impl std::fmt::Debug for SolanaGeyserConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SolanaGeyserConfig")
            .field("endpoint", &"[REDACTED]")
            .field("token", &self.token.as_ref().map(|_| "[REDACTED]"))
            .field("program_filters", &self.program_filters)
            .finish()
    }
}

impl SolanaGeyserConfig {
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let endpoint = preferred_env(
            nonempty_env("AEGIS_SOLANA_GEYSER_ENDPOINT"),
            preferred_env(
                nonempty_env("SOLANA_GEYSER_URL"),
                nonempty_env("GEYSER_ENDPOINT"),
            ),
        );
        let token = preferred_env(
            nonempty_env("AEGIS_SOLANA_GEYSER_TOKEN"),
            preferred_env(
                nonempty_env("SOLANA_GEYSER_X_TOKEN"),
                nonempty_env("GEYSER_X_TOKEN"),
            ),
        );
        let filters = nonempty_env("AEGIS_SOLANA_GEYSER_PROGRAM_FILTERS");
        Self::from_values(endpoint, token, filters.as_deref())
    }

    fn from_values(
        endpoint: Option<String>,
        token: Option<String>,
        filters: Option<&str>,
    ) -> anyhow::Result<Option<Self>> {
        let program_filters: Vec<String> = filters
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect();
        if endpoint.is_none() && token.is_none() && program_filters.is_empty() {
            return Ok(None);
        }
        let endpoint =
            endpoint.ok_or_else(|| anyhow::anyhow!("AEGIS_SOLANA_GEYSER_ENDPOINT is required"))?;
        validate_endpoint(&endpoint)?;
        for program in &program_filters {
            validate_pubkey("AEGIS_SOLANA_GEYSER_PROGRAM_FILTERS", program)?;
        }
        Ok(Some(Self {
            endpoint,
            token,
            program_filters,
        }))
    }
}

fn nonempty_env(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn preferred_env(primary: Option<String>, alias: Option<String>) -> Option<String> {
    primary.or(alias)
}

fn validate_endpoint(endpoint: &str) -> anyhow::Result<()> {
    let (scheme, remainder) = endpoint
        .split_once("://")
        .ok_or_else(|| anyhow::anyhow!("AEGIS_SOLANA_GEYSER_ENDPOINT must be an HTTP(S) URL"))?;
    anyhow::ensure!(
        matches!(scheme, "http" | "https"),
        "AEGIS_SOLANA_GEYSER_ENDPOINT must use http or https"
    );
    let authority = remainder.split('/').next().unwrap_or_default();
    anyhow::ensure!(
        !authority.is_empty() && !authority.contains('@'),
        "AEGIS_SOLANA_GEYSER_ENDPOINT must include a host and must not embed credentials"
    );
    anyhow::ensure!(
        !remainder.contains('?') && !remainder.contains('#'),
        "AEGIS_SOLANA_GEYSER_ENDPOINT must not contain query parameters or fragments; use AEGIS_SOLANA_GEYSER_TOKEN"
    );
    Ok(())
}

fn validate_pubkey(name: &str, value: &str) -> anyhow::Result<()> {
    let decoded = bs58::decode(value)
        .into_vec()
        .map_err(|_| anyhow::anyhow!("{name} entries must be base58 Solana public keys"))?;
    anyhow::ensure!(
        decoded.len() == 32,
        "{name} entries must decode to 32-byte Solana public keys"
    );
    Ok(())
}

#[derive(Debug, Clone, Serialize)]
pub struct MempoolSnapshot {
    pub configured: bool,
    pub connected: bool,
    pub token_configured: bool,
    pub status: String,
    pub source: &'static str,
    pub commitment: &'static str,
    pub latest_slot: Option<u64>,
    pub observed_count: u64,
    pub program_filters: Vec<String>,
    pub last_error: Option<String>,
    pub transactions: Vec<ObservedTransaction>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ObservedTransaction {
    pub signature: String,
    pub slot: u64,
    pub seen_at_ms: u64,
    pub execution_status: &'static str,
    pub fee_lamports: Option<u64>,
    pub account_count: usize,
    pub program_ids: Vec<String>,
}

impl std::fmt::Debug for SolanaMempool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SolanaMempool")
            .field("snapshot", &self.snapshot())
            .finish()
    }
}

impl SolanaMempool {
    pub fn configure(&self, config: &SolanaGeyserConfig) {
        let mut state = self.inner.write();
        state.configured = true;
        state.token_configured = config.token.is_some();
        state.program_filters.clone_from(&config.program_filters);
        state.status = FeedStatus::Connecting;
    }

    pub fn set_feed_state(&self, connected: bool, error: Option<String>) {
        let mut state = self.inner.write();
        state.connected = connected;
        state.last_error = error;
        state.status = if !state.configured {
            FeedStatus::NotConfigured
        } else if connected {
            FeedStatus::Live
        } else {
            FeedStatus::Reconnecting
        };
    }

    pub fn observe_slot(&self, slot: u64) {
        let mut state = self.inner.write();
        state.latest_slot = Some(state.latest_slot.unwrap_or(0).max(slot));
    }

    pub fn observe_transaction(&self, transaction: ObservedTransaction) {
        let mut state = self.inner.write();
        state.latest_slot = Some(state.latest_slot.unwrap_or(0).max(transaction.slot));
        if state
            .transactions
            .iter()
            .any(|seen| seen.signature == transaction.signature)
        {
            return;
        }
        state.observed_count = state.observed_count.saturating_add(1);
        state.transactions.push_front(transaction);
        state.transactions.truncate(MAX_TRANSACTIONS);
    }

    pub fn snapshot(&self) -> MempoolSnapshot {
        let state = self.inner.read();
        MempoolSnapshot {
            configured: state.configured,
            connected: state.connected,
            token_configured: state.token_configured,
            status: state.status.as_str().to_owned(),
            source: "Yellowstone Geyser processed transaction stream",
            commitment:
                "processed; observed after validator processing, not a global pending mempool",
            latest_slot: state.latest_slot,
            observed_count: state.observed_count,
            program_filters: state.program_filters.clone(),
            last_error: state.last_error.clone(),
            transactions: state.transactions.iter().cloned().collect(),
        }
    }
}

#[cfg(unix)]
pub(crate) fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transaction(signature: &str, slot: u64) -> ObservedTransaction {
        ObservedTransaction {
            signature: signature.to_owned(),
            slot,
            seen_at_ms: 1,
            execution_status: "processed",
            fee_lamports: Some(5_000),
            account_count: 2,
            program_ids: vec!["11111111111111111111111111111111".to_owned()],
        }
    }

    #[test]
    fn exposes_processed_feed_status_and_transactions_without_paper_trading() {
        let mempool = SolanaMempool::default();
        let initial = mempool.snapshot();
        assert_eq!(initial.status, "not_configured");
        assert!(initial.transactions.is_empty());

        mempool.configure(&SolanaGeyserConfig {
            endpoint: "https://geyser.invalid".to_owned(),
            token: Some("test-token".to_owned()),
            program_filters: Vec::new(),
        });
        mempool.set_feed_state(true, None);
        mempool.observe_transaction(transaction("signature-1", 42));
        let snapshot = mempool.snapshot();

        assert_eq!(snapshot.status, "live");
        assert!(snapshot.token_configured);
        assert_eq!(
            snapshot.commitment,
            "processed; observed after validator processing, not a global pending mempool"
        );
        assert_eq!(snapshot.latest_slot, Some(42));
        assert_eq!(snapshot.observed_count, 1);
        assert_eq!(snapshot.transactions[0].signature, "signature-1");
    }

    #[test]
    fn deduplicates_transactions_and_keeps_latest_slot_monotonic() {
        let mempool = SolanaMempool::default();
        mempool.observe_transaction(transaction("signature-1", 42));
        mempool.observe_transaction(transaction("signature-1", 43));
        mempool.observe_slot(40);

        let snapshot = mempool.snapshot();
        assert_eq!(snapshot.transactions.len(), 1);
        assert_eq!(snapshot.observed_count, 1);
        assert_eq!(snapshot.latest_slot, Some(43));
    }

    #[test]
    fn geyser_config_requires_a_safe_endpoint_and_valid_filters() {
        assert!(SolanaGeyserConfig::from_values(None, None, None)
            .unwrap()
            .is_none());
        assert!(SolanaGeyserConfig::from_values(
            Some("https://grpc.example.com".to_owned()),
            Some("secret".to_owned()),
            Some("11111111111111111111111111111111")
        )
        .is_ok());
        assert!(SolanaGeyserConfig::from_values(
            Some("https://grpc.example.com?token=secret".to_owned()),
            None,
            None
        )
        .is_err());
        assert!(SolanaGeyserConfig::from_values(
            Some("ftp://grpc.example.com".to_owned()),
            None,
            None
        )
        .is_err());
        assert!(SolanaGeyserConfig::from_values(
            Some("https://grpc.example.com".to_owned()),
            None,
            Some("not-a-public-key")
        )
        .is_err());
    }

    #[test]
    fn canonical_geyser_environment_values_take_precedence_over_aliases() {
        assert_eq!(
            preferred_env(
                Some("canonical".to_owned()),
                preferred_env(
                    Some("new-alias".to_owned()),
                    Some("existing-alias".to_owned())
                )
            )
            .as_deref(),
            Some("canonical")
        );
        assert_eq!(
            preferred_env(
                None,
                preferred_env(
                    Some("new-alias".to_owned()),
                    Some("existing-alias".to_owned())
                )
            )
            .as_deref(),
            Some("new-alias")
        );
        assert_eq!(
            preferred_env(None, preferred_env(None, Some("existing-alias".to_owned()))).as_deref(),
            Some("existing-alias")
        );
    }
}
