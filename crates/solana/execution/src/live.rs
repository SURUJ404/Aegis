//! Solana live executor implementation.

use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use ed25519_dalek::{Signer, SigningKey};
use futures_util::{SinkExt, StreamExt};
use lq_core::bus::EventBus;
use lq_core::event::ExecutionEvent;
use lq_core::models::FillEvent;
use lq_types::{Exchange, Price, Qty, Side, Symbol, TimestampMs};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use uuid::Uuid;

/// Errors from the Solana execution path.
#[derive(Debug, thiserror::Error)]
pub enum SolanaExecError {
    #[error("missing or malformed {0}")]
    Credential(&'static str),
    #[error("RPC error: {0}")]
    Rpc(String),
    #[error("HTTP error: {0}")]
    Http(String),
    #[error("transaction decode error: {0}")]
    Decode(String),
    #[error("transaction was not confirmed before the deadline")]
    Expired,
    #[error("transaction failed on-chain: {0}")]
    OnChain(String),
    #[error("Jupiter build error: {0}")]
    Jupiter(String),
}

/// Executor configuration.
#[derive(Debug, Clone)]
pub struct SolanaConfig {
    pub rpc_url: String,
    pub ws_url: String,
    pub jupiter_base: String,
    /// Fallback priority fee (micro-lamports per compute unit) when the RPC
    /// prioritization-fee sample is unavailable.
    pub priority_fee_micro_lamports: u64,
    /// Confirmation deadline.
    pub confirm_timeout: Duration,
}

impl Default for SolanaConfig {
    fn default() -> Self {
        Self {
            rpc_url: "https://api.mainnet-beta.solana.com".into(),
            ws_url: "wss://api.mainnet-beta.solana.com".into(),
            jupiter_base: "https://quote-api.jup.ag/v6".into(),
            priority_fee_micro_lamports: 50_000,
            confirm_timeout: Duration::from_secs(30),
        }
    }
}

/// A swap the caller wants executed.
#[derive(Debug, Clone)]
pub struct SolanaOrderIntent {
    pub order_id: Uuid,
    pub venue: Exchange,
    pub symbol: Symbol,
    pub side: Side,
    pub input_mint: String,
    pub output_mint: String,
    /// Input amount in base units.
    pub amount: u64,
    /// Slippage tolerance in basis points.
    pub slippage_bps: u16,
    /// Expected execution price (for the emitted fill event).
    pub expected_price: Price,
    /// Expected base quantity (output/base units).
    pub expected_qty: Qty,
}

/// Jupiter quote/swap request parameters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JupiterSwapRequest {
    pub input_mint: String,
    pub output_mint: String,
    pub amount: u64,
    pub slippage_bps: u16,
    pub user_public_key: String,
}

/// Result of an execution attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionResult {
    pub signature: String,
    pub confirmed: bool,
}

/// Live Solana executor.
pub struct SolanaLiveExecutor {
    cfg: SolanaConfig,
    payer: Arc<SigningKey>,
    payer_pubkey: String,
    http: reqwest::Client,
}

impl std::fmt::Debug for SolanaLiveExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SolanaLiveExecutor")
            .field("rpc_url", &self.cfg.rpc_url)
            .field("payer", &self.payer_pubkey)
            .finish_non_exhaustive()
    }
}

impl SolanaLiveExecutor {
    pub fn new(cfg: SolanaConfig, payer: SigningKey) -> Self {
        let pubkey = bs58::encode(payer.verifying_key().to_bytes()).into_string();
        Self {
            cfg,
            payer: Arc::new(payer),
            payer_pubkey: pubkey,
            http: reqwest::Client::new(),
        }
    }

    /// Load the payer from `AEGIS_SOLANA_PRIVATE_KEY` (base58 64-byte keypair
    /// or 32-byte seed, or hex). RPC endpoints default to mainnet and can be
    /// overridden with `SOLANA_RPC_URL` / `SOLANA_WS_URL`.
    pub fn from_env() -> Result<Self, SolanaExecError> {
        let raw = std::env::var("AEGIS_SOLANA_PRIVATE_KEY")
            .map_err(|_| SolanaExecError::Credential("AEGIS_SOLANA_PRIVATE_KEY"))?;
        let mut cfg = SolanaConfig::default();
        if let Ok(url) = std::env::var("SOLANA_RPC_URL") {
            cfg.rpc_url = url;
        }
        if let Ok(url) = std::env::var("SOLANA_WS_URL") {
            cfg.ws_url = url;
        }
        if let Ok(url) = std::env::var("JUPITER_API_URL") {
            cfg.jupiter_base = url;
        }
        Ok(Self::new(cfg, decode_key(&raw)?))
    }

    pub fn public_key(&self) -> &str {
        &self.payer_pubkey
    }

    /// Dynamic priority fee: samples recent prioritization fees from the RPC
    /// and takes the 75th percentile, falling back to the configured value.
    pub async fn dynamic_priority_fee(&self) -> u64 {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "getRecentPrioritizationFees",
            "params": [[]],
        });
        let Ok(value) = self.rpc(&body).await else {
            return self.cfg.priority_fee_micro_lamports;
        };
        let mut fees: Vec<u64> = value
            .get("result")
            .and_then(|r| r.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|e| e.get("prioritizationFee").and_then(|f| f.as_u64()))
                    .collect()
            })
            .unwrap_or_default();
        if fees.is_empty() {
            return self.cfg.priority_fee_micro_lamports;
        }
        fees.sort_unstable();
        fees[(fees.len() * 3) / 4].max(self.cfg.priority_fee_micro_lamports)
    }

    /// Build a Jupiter V6 swap transaction with a dynamic priority fee.
    pub async fn build_jupiter_swap(
        &self,
        req: &JupiterSwapRequest,
    ) -> Result<Vec<u8>, SolanaExecError> {
        let quote_url = format!(
            "{}/quote?inputMint={}&outputMint={}&amount={}&slippageBps={}",
            self.cfg.jupiter_base, req.input_mint, req.output_mint, req.amount, req.slippage_bps
        );
        let quote: Value = self
            .http
            .get(&quote_url)
            .send()
            .await
            .map_err(|e| SolanaExecError::Http(e.to_string()))?
            .error_for_status()
            .map_err(|e| SolanaExecError::Jupiter(e.to_string()))?
            .json()
            .await
            .map_err(|e| SolanaExecError::Jupiter(e.to_string()))?;
        let fee = self.dynamic_priority_fee().await;
        let body = json!({
            "quoteResponse": quote,
            "userPublicKey": req.user_public_key,
            "wrapAndUnwrapSol": true,
            "dynamicComputeUnitLimit": true,
            "prioritizationFeeLamports": {
                "priorityLevelWithMaxLamports": {
                    "maxLamports": fee,
                    "priorityLevel": "high",
                }
            }
        });
        let swap: Value = self
            .http
            .post(format!("{}/swap", self.cfg.jupiter_base))
            .json(&body)
            .send()
            .await
            .map_err(|e| SolanaExecError::Http(e.to_string()))?
            .error_for_status()
            .map_err(|e| SolanaExecError::Jupiter(e.to_string()))?
            .json()
            .await
            .map_err(|e| SolanaExecError::Jupiter(e.to_string()))?;
        let b64 = swap
            .get("swapTransaction")
            .and_then(|v| v.as_str())
            .ok_or_else(|| SolanaExecError::Jupiter(format!("no swapTransaction: {swap}")))?;
        BASE64
            .decode(b64)
            .map_err(|e| SolanaExecError::Decode(e.to_string()))
    }

    /// Sign an unsigned `VersionedTransaction` in place and submit it with
    /// `skipPreflight = true` at `processed` commitment.
    pub async fn sign_and_submit(&self, tx: &[u8]) -> Result<String, SolanaExecError> {
        let signed = self.sign_transaction(tx)?;
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "sendTransaction",
            "params": [
                BASE64.encode(&signed),
                {
                    "encoding": "base64",
                    "skipPreflight": true,
                    "preflightCommitment": "processed",
                    "maxRetries": 0,
                }
            ],
        });
        let value = self.rpc(&body).await?;
        value
            .get("result")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .ok_or_else(|| SolanaExecError::Rpc(value.to_string()))
    }

    /// Fill the payer's signature slot of a serialized `VersionedTransaction`.
    pub fn sign_transaction(&self, tx: &[u8]) -> Result<Vec<u8>, SolanaExecError> {
        let (sig_count, sigs_start) =
            read_compact_u16(tx, 0).ok_or_else(|| SolanaExecError::Decode("short tx".into()))?;
        if sig_count == 0 {
            return Err(SolanaExecError::Decode("no signature slots".into()));
        }
        let sigs_end = sigs_start + sig_count * 64;
        if tx.len() <= sigs_end {
            return Err(SolanaExecError::Decode("truncated signatures".into()));
        }
        let message = &tx[sigs_end..];
        let signature = self.payer.sign(message);
        let mut out = tx.to_vec();
        out[sigs_start..sigs_start + 64].copy_from_slice(&signature.to_bytes());
        Ok(out)
    }

    /// Wait for a signature to reach `processed` commitment.
    ///
    /// Uses the RPC WebSocket `signatureSubscribe` stream first and falls back
    /// to `getSignatureStatuses` polling if the socket cannot be reached.
    pub async fn await_confirmation(&self, signature: &str) -> Result<(), SolanaExecError> {
        if self
            .signature_subscribe(signature, self.cfg.confirm_timeout)
            .await
            .is_ok()
        {
            return Ok(());
        }
        let deadline = tokio::time::Instant::now() + self.cfg.confirm_timeout;
        while tokio::time::Instant::now() < deadline {
            let body = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "getSignatureStatuses",
                "params": [[signature], { "searchTransactionHistory": false }],
            });
            if let Ok(value) = self.rpc(&body).await {
                if let Some(status) = value.pointer("/result/value/0").filter(|v| !v.is_null()) {
                    if let Some(err) = status.get("err").filter(|e| !e.is_null()) {
                        return Err(SolanaExecError::OnChain(err.to_string()));
                    }
                    if status
                        .get("confirmationStatus")
                        .and_then(|s| s.as_str())
                        .is_some()
                    {
                        return Ok(());
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        Err(SolanaExecError::Expired)
    }

    async fn signature_subscribe(
        &self,
        signature: &str,
        timeout: Duration,
    ) -> Result<(), SolanaExecError> {
        let (mut ws, _) = tokio::time::timeout(timeout, connect_async(&self.cfg.ws_url))
            .await
            .map_err(|_| SolanaExecError::Expired)?
            .map_err(|e| SolanaExecError::Rpc(e.to_string()))?;
        let sub = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "signatureSubscribe",
            "params": [signature, { "commitment": "processed" }],
        });
        ws.send(Message::Text(sub.to_string()))
            .await
            .map_err(|e| SolanaExecError::Rpc(e.to_string()))?;
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(SolanaExecError::Expired);
            }
            let msg = tokio::time::timeout(remaining, ws.next())
                .await
                .map_err(|_| SolanaExecError::Expired)?;
            let Some(Ok(msg)) = msg else {
                return Err(SolanaExecError::Expired);
            };
            if let Message::Text(text) = msg {
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };
                if let Some(err) = value.pointer("/params/result/value/err") {
                    if !err.is_null() {
                        return Err(SolanaExecError::OnChain(err.to_string()));
                    }
                }
                if value.pointer("/params/result/value/slot").is_some() {
                    return Ok(());
                }
                if let Some(err) = value.get("error") {
                    return Err(SolanaExecError::Rpc(err.to_string()));
                }
            }
        }
    }

    /// Execute an intent end-to-end and publish the outcome onto the execution
    /// bus: `Fill` on confirmation, `Expired` if the deadline passes.
    pub async fn execute(
        &self,
        intent: &SolanaOrderIntent,
        bus: &Arc<EventBus>,
    ) -> Result<ActionResult, SolanaExecError> {
        let tx = self
            .build_jupiter_swap(&JupiterSwapRequest {
                input_mint: intent.input_mint.clone(),
                output_mint: intent.output_mint.clone(),
                amount: intent.amount,
                slippage_bps: intent.slippage_bps,
                user_public_key: self.payer_pubkey.clone(),
            })
            .await;
        let signature = match tx {
            Ok(tx) => self.sign_and_submit(&tx).await?,
            Err(err) => {
                self.publish_expired(intent, bus).await;
                return Err(err);
            }
        };
        match self.await_confirmation(&signature).await {
            Ok(()) => {
                let ts = TimestampMs::now();
                let _ = bus
                    .execution()
                    .publish_blocking(ExecutionEvent::Fill(FillEvent {
                        execution_id: Uuid::new_v4(),
                        order_id: intent.order_id,
                        client_order_id: intent.order_id.to_string(),
                        venue: intent.venue,
                        symbol: intent.symbol.clone(),
                        side: intent.side,
                        price: intent.expected_price,
                        qty: intent.expected_qty,
                        fee: lq_types::Amount::ZERO,
                        fee_currency: "SOL".into(),
                        exchange_ts: ts,
                        event_ts: ts,
                    }))
                    .await;
                Ok(ActionResult {
                    signature,
                    confirmed: true,
                })
            }
            Err(err) => {
                self.publish_expired(intent, bus).await;
                Err(err)
            }
        }
    }

    async fn publish_expired(&self, intent: &SolanaOrderIntent, bus: &Arc<EventBus>) {
        let _ = bus
            .execution()
            .publish_blocking(ExecutionEvent::Expired {
                order_id: intent.order_id,
                venue: intent.venue,
                ts: TimestampMs::now(),
            })
            .await;
    }

    async fn rpc(&self, body: &Value) -> Result<Value, SolanaExecError> {
        let value: Value = self
            .http
            .post(&self.cfg.rpc_url)
            .json(body)
            .send()
            .await
            .map_err(|e| SolanaExecError::Http(e.to_string()))?
            .json()
            .await
            .map_err(|e| SolanaExecError::Rpc(e.to_string()))?;
        if let Some(err) = value.get("error") {
            return Err(SolanaExecError::Rpc(err.to_string()));
        }
        Ok(value)
    }
}

/// Read a Solana compact-u16 (LEB128) at `offset`. Returns the value and the
/// offset immediately after it.
fn read_compact_u16(bytes: &[u8], offset: usize) -> Option<(usize, usize)> {
    let mut value = 0usize;
    let mut shift = 0u32;
    let mut pos = offset;
    loop {
        let byte = *bytes.get(pos)?;
        value |= ((byte & 0x7f) as usize) << shift;
        pos += 1;
        if byte & 0x80 == 0 {
            return Some((value, pos));
        }
        shift += 7;
        if shift > 14 {
            return None;
        }
    }
}

fn decode_key(raw: &str) -> Result<SigningKey, SolanaExecError> {
    let raw = raw.trim();
    let bytes = if let Ok(bytes) = bs58::decode(raw).into_vec() {
        bytes
    } else if let Some(hex) = raw
        .strip_prefix("0x")
        .or_else(|| (raw.len() == 64 && raw.chars().all(|c| c.is_ascii_hexdigit())).then_some(raw))
    {
        let mut out = Vec::with_capacity(hex.len() / 2);
        let b = hex.as_bytes();
        let mut i = 0;
        while i + 1 < b.len() {
            let hi = (b[i] as char)
                .to_digit(16)
                .ok_or(SolanaExecError::Credential("AEGIS_SOLANA_PRIVATE_KEY"))?;
            let lo = (b[i + 1] as char)
                .to_digit(16)
                .ok_or(SolanaExecError::Credential("AEGIS_SOLANA_PRIVATE_KEY"))?;
            out.push((hi * 16 + lo) as u8);
            i += 2;
        }
        out
    } else {
        return Err(SolanaExecError::Credential("AEGIS_SOLANA_PRIVATE_KEY"));
    };
    // A 64-byte keypair is seed || public key; the first 32 bytes are the seed.
    if bytes.len() >= 32 {
        let mut seed = [0u8; 32];
        seed.copy_from_slice(&bytes[..32]);
        return Ok(SigningKey::from_bytes(&seed));
    }
    Err(SolanaExecError::Credential("AEGIS_SOLANA_PRIVATE_KEY"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn executor() -> SolanaLiveExecutor {
        SolanaLiveExecutor::new(SolanaConfig::default(), SigningKey::from_bytes(&[5u8; 32]))
    }

    /// Build a synthetic unsigned v0-style transaction: 1 signature slot of
    /// zeros followed by an arbitrary message.
    fn unsigned_tx(message: &[u8]) -> Vec<u8> {
        let mut tx = vec![1u8];
        tx.extend_from_slice(&[0u8; 64]);
        tx.extend_from_slice(message);
        tx
    }

    #[test]
    fn signs_message_bytes_in_first_slot() {
        let ex = executor();
        let message = b"hello-solana-message";
        let signed = ex.sign_transaction(&unsigned_tx(message)).unwrap();
        assert_eq!(signed[0], 1);
        let sig = ed25519_dalek::Signature::from_slice(&signed[1..65]).unwrap();
        use ed25519_dalek::Verifier;
        assert!(ex.payer.verifying_key().verify(message, &sig).is_ok());
        assert_eq!(&signed[65..], message);
    }

    #[test]
    fn rejects_truncated_transaction() {
        let ex = executor();
        assert!(ex.sign_transaction(&[]).is_err());
        assert!(ex.sign_transaction(&[1, 0, 0]).is_err());
    }

    #[test]
    fn compact_u16_parses_offsets() {
        assert_eq!(read_compact_u16(&[1, 0xd2, 0x04], 0), Some((1, 1)));
        assert_eq!(read_compact_u16(&[0x82, 0x01], 0), Some((130, 2)));
        assert_eq!(read_compact_u16(&[0x80], 0), None);
    }

    #[test]
    fn decoder_accepts_32_byte_seed_and_64_byte_keypair() {
        let seed = [9u8; 32];
        let b58 = bs58::encode(seed).into_string();
        let key = decode_key(&b58).unwrap();
        assert_eq!(key.to_bytes(), seed);

        let mut pair = seed.to_vec();
        pair.extend_from_slice(&[3u8; 32]);
        let key = decode_key(&bs58::encode(pair).into_string()).unwrap();
        assert_eq!(key.to_bytes(), seed);
    }

    #[tokio::test]
    async fn expired_is_published_without_network() {
        // No RPC is reachable; `execute` must still fail closed and publish
        // Expired rather than hanging.
        let bus = Arc::new(EventBus::new());
        let mut sub = bus.execution().subscribe();
        let intent = SolanaOrderIntent {
            order_id: Uuid::new_v4(),
            venue: Exchange::RaydiumClmm,
            symbol: Symbol("SOL-USDC".into()),
            side: Side::Bid,
            input_mint: "So11111111111111111111111111111111111111112".into(),
            output_mint: "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v".into(),
            amount: 1,
            slippage_bps: 50,
            expected_price: Price::from(100),
            expected_qty: Qty::from(1),
        };
        let cfg = SolanaConfig {
            jupiter_base: "http://127.0.0.1:1".into(),
            confirm_timeout: Duration::from_millis(50),
            ..SolanaConfig::default()
        };
        let ex = SolanaLiveExecutor::new(cfg, SigningKey::from_bytes(&[5u8; 32]));
        let _ = ex.execute(&intent, &bus).await;
        // Either the quote call fails (Expired published) or it is unreachable.
        let ev = tokio::time::timeout(Duration::from_secs(2), sub.recv()).await;
        assert!(matches!(ev, Ok(Some(ExecutionEvent::Expired { .. }))));
    }
}
