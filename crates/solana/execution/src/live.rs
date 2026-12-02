//! Mainnet-capable Jupiter Swap API v2 execution, explicitly disabled by default.

use std::{future::Future, time::Duration};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use ed25519_dalek::{Signer, SigningKey};
use lq_core::bus::EventBus;
use lq_core::event::ExecutionEvent;
use lq_core::models::FillEvent;
use lq_solana_types::SolanaProgram;
use lq_types::{Amount, Exchange, Price, Qty, Side, TimestampMs};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::{json, Value};
use solana_pubkey::Pubkey;
use solana_signature::Signature;
use solana_transaction::versioned::VersionedTransaction;
use uuid::Uuid;
use zeroize::{Zeroize, Zeroizing};

use crate::OrderIntent;

pub const WSOL_MINT: &str = "So11111111111111111111111111111111111111112";
pub const USDC_MINT: &str = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
const SOL_USDC_SYMBOL: &str = "SOL-USDC";
const DEFAULT_JUPITER_BASE: &str = "https://api.jup.ag/swap/v2";

/// Errors from the Solana execution path.
#[derive(Debug, thiserror::Error)]
pub enum SolanaExecError {
    #[error("missing or malformed {0}")]
    Credential(&'static str),
    #[error("invalid live execution configuration: {0}")]
    InvalidConfig(String),
    #[error("live Solana execution is disabled")]
    Disabled,
    #[error("RPC error: {0}")]
    Rpc(String),
    #[error("HTTP error: {0}")]
    Http(String),
    #[error("transaction decode error: {0}")]
    Decode(String),
    #[error("transaction signer does not match the configured payer")]
    WrongPayer,
    #[error("Jupiter order rejected: {0}")]
    Jupiter(String),
    #[error("could not persist the signed Solana transaction before submission: {0}")]
    Persistence(String),
    #[error(
        "execution outcome is unknown for order {order_id} (signature {signature}); reconcile before retrying"
    )]
    OutcomeUnknown { order_id: Uuid, signature: String },
    #[error("intent expired before execution")]
    Expired,
}

/// Executor configuration. Live execution defaults off and requires an
/// explicit environment opt-in plus a Jupiter API key and signing key.
pub struct SolanaConfig {
    pub rpc_url: String,
    pub jupiter_base: String,
    pub live_enabled: bool,
    pub max_slippage_bps: u16,
    jupiter_api_key: Option<Zeroizing<String>>,
}

impl Default for SolanaConfig {
    fn default() -> Self {
        Self {
            rpc_url: "https://api.mainnet-beta.solana.com".into(),
            jupiter_base: DEFAULT_JUPITER_BASE.into(),
            live_enabled: false,
            max_slippage_bps: 50,
            jupiter_api_key: None,
        }
    }
}

impl std::fmt::Debug for SolanaConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SolanaConfig")
            .field("rpc_url", &"[REDACTED]")
            .field("jupiter_base", &self.jupiter_base)
            .field("live_enabled", &self.live_enabled)
            .field("max_slippage_bps", &self.max_slippage_bps)
            .field(
                "jupiter_api_key",
                &self.jupiter_api_key.as_ref().map(|_| "[REDACTED]"),
            )
            .finish_non_exhaustive()
    }
}

impl SolanaConfig {
    fn from_env() -> Result<Self, SolanaExecError> {
        if !env_bool("AEGIS_SOLANA_LIVE_EXECUTION", false)? {
            return Err(SolanaExecError::Disabled);
        }

        let mut cfg = Self {
            live_enabled: true,
            jupiter_api_key: Some(Zeroizing::new(required_env(
                "AEGIS_SOLANA_JUPITER_API_KEY",
            )?)),
            ..Self::default()
        };
        if let Some(value) = nonempty_env("SOLANA_RPC_URL") {
            cfg.rpc_url = value;
        }
        if let Some(value) = nonempty_env("JUPITER_API_URL") {
            cfg.jupiter_base = value.trim_end_matches('/').to_owned();
        }
        if let Some(value) = nonempty_env("AEGIS_SOLANA_MAX_SLIPPAGE_BPS") {
            cfg.max_slippage_bps = value.parse().map_err(|_| {
                SolanaExecError::InvalidConfig(
                    "AEGIS_SOLANA_MAX_SLIPPAGE_BPS must be an integer".into(),
                )
            })?;
        }
        if !(1..=100).contains(&cfg.max_slippage_bps) {
            return Err(SolanaExecError::InvalidConfig(
                "AEGIS_SOLANA_MAX_SLIPPAGE_BPS must be between 1 and 100".into(),
            ));
        }
        require_url_scheme(&cfg.rpc_url, &["https://"], "SOLANA_RPC_URL")?;
        require_url_scheme(&cfg.jupiter_base, &["https://"], "JUPITER_API_URL")?;
        Ok(cfg)
    }
}

/// Result of a completed Jupiter swap.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActionResult {
    pub signature: String,
    pub confirmed: bool,
    pub total_input_amount: u64,
    pub total_output_amount: u64,
    pub network_fee_lamports: u64,
}

/// Mainnet-capable Jupiter executor. Construction from the environment is
/// fail-closed and cannot be used unless `AEGIS_SOLANA_LIVE_EXECUTION=true`.
pub struct SolanaLiveExecutor {
    cfg: SolanaConfig,
    payer: SigningKey,
    payer_pubkey: Pubkey,
    payer_pubkey_base58: String,
    http: reqwest::Client,
}

impl std::fmt::Debug for SolanaLiveExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SolanaLiveExecutor")
            .field("payer", &self.payer_pubkey_base58)
            .field("live_enabled", &self.cfg.live_enabled)
            .field("rpc_url", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

impl SolanaLiveExecutor {
    pub fn new(cfg: SolanaConfig, payer: SigningKey) -> Self {
        let payer_pubkey = Pubkey::new_from_array(payer.verifying_key().to_bytes());
        let payer_pubkey_base58 = payer_pubkey.to_string();
        Self {
            cfg,
            payer,
            payer_pubkey,
            payer_pubkey_base58,
            http: reqwest::Client::builder()
                .timeout(Duration::from_secs(15))
                .build()
                .expect("static HTTP client configuration is valid"),
        }
    }

    pub fn from_env() -> Result<Self, SolanaExecError> {
        let cfg = SolanaConfig::from_env()?;
        let raw_key = Zeroizing::new(required_env("AEGIS_SOLANA_PRIVATE_KEY")?);
        Ok(Self::new(cfg, decode_key(&raw_key)?))
    }

    pub fn public_key(&self) -> &str {
        &self.payer_pubkey_base58
    }

    pub fn live_enabled(&self) -> bool {
        self.cfg.live_enabled
    }

    /// Fetches the SOL-to-USDC output for a quote-only request. Jupiter applies
    /// its own dynamic priority-fee and landing policy on `/order` + `/execute`.
    pub async fn quote_output(
        &self,
        input_mint: &str,
        output_mint: &str,
        amount: u64,
    ) -> Result<u64, SolanaExecError> {
        if amount == 0 {
            return Err(SolanaExecError::InvalidConfig(
                "quote amount must be positive".into(),
            ));
        }
        let order = self
            .request_order(input_mint, output_mint, amount, None, None)
            .await?;
        parse_amount(&order.out_amount, "Jupiter outAmount")
    }

    pub async fn sol_balance_lamports(&self) -> Result<u64, SolanaExecError> {
        let value = self
            .rpc(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "getBalance",
                "params": [self.payer_pubkey_base58, {"commitment": "confirmed"}],
            }))
            .await?;
        value
            .pointer("/result/value")
            .and_then(Value::as_u64)
            .ok_or_else(|| SolanaExecError::Rpc("getBalance returned no value".into()))
    }

    pub async fn token_balance(&self, mint: &str) -> Result<u64, SolanaExecError> {
        let value = self
            .rpc(&json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "getTokenAccountsByOwner",
                "params": [
                    self.payer_pubkey_base58,
                    {"mint": mint},
                    {"encoding": "jsonParsed", "commitment": "confirmed"},
                ],
            }))
            .await?;
        let accounts = value
            .pointer("/result/value")
            .and_then(Value::as_array)
            .ok_or_else(|| SolanaExecError::Rpc("token account response is malformed".into()))?;
        accounts.iter().try_fold(0u64, |total, account| {
            let amount = account
                .pointer("/account/data/parsed/info/tokenAmount/amount")
                .and_then(Value::as_str)
                .ok_or_else(|| SolanaExecError::Rpc("token account balance is malformed".into()))?
                .parse::<u64>()
                .map_err(|_| SolanaExecError::Rpc("token account balance is malformed".into()))?;
            total
                .checked_add(amount)
                .ok_or_else(|| SolanaExecError::Rpc("token balance overflow".into()))
        })
    }

    /// Sign a Jupiter v0 transaction after verifying that its fee payer is
    /// this executor's key. Other required signer slots remain untouched for
    /// JupiterZ's managed `/execute` partial-signature flow.
    pub fn sign_transaction(&self, tx: &[u8]) -> Result<Vec<u8>, SolanaExecError> {
        let mut transaction: VersionedTransaction =
            bincode::deserialize(tx).map_err(|error| SolanaExecError::Decode(error.to_string()))?;
        let required = transaction.message.header().num_required_signatures as usize;
        if required == 0 || transaction.signatures.len() != required {
            return Err(SolanaExecError::Decode(
                "transaction signer count is invalid".into(),
            ));
        }
        let fee_payer = transaction
            .message
            .static_account_keys()
            .first()
            .ok_or_else(|| SolanaExecError::Decode("transaction has no fee payer".into()))?;
        if fee_payer != &self.payer_pubkey {
            return Err(SolanaExecError::WrongPayer);
        }
        let message = transaction.message.serialize();
        let signature = self.payer.sign(&message);
        transaction.signatures[0] = Signature::from(signature.to_bytes());
        bincode::serialize(&transaction).map_err(|error| SolanaExecError::Decode(error.to_string()))
    }

    /// Execute a single bounded SOL/USDC intent. It uses Jupiter's current
    /// `/order` + `/execute` API and publishes only the actual executed
    /// quantities returned by Jupiter.
    pub async fn execute(
        &self,
        intent: &OrderIntent,
        bus: &EventBus,
    ) -> Result<ActionResult, SolanaExecError> {
        self.execute_with_submit_hook(intent, bus, |_, _| async { Ok(()) })
            .await
    }

    pub async fn execute_with_submit_hook<F, Fut>(
        &self,
        intent: &OrderIntent,
        bus: &EventBus,
        before_submit: F,
    ) -> Result<ActionResult, SolanaExecError>
    where
        F: FnOnce(Uuid, &str) -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        if !self.cfg.live_enabled {
            return Err(SolanaExecError::Disabled);
        }
        validate_intent(intent, self.cfg.max_slippage_bps)?;
        if intent.is_expired(TimestampMs::now().as_u64()) {
            self.publish(
                bus,
                ExecutionEvent::Expired {
                    order_id: intent.id,
                    venue: Exchange::Jupiter,
                    ts: TimestampMs::now(),
                },
            )
            .await;
            return Err(SolanaExecError::Expired);
        }

        let result = self.execute_inner(intent, before_submit).await;
        match result {
            Ok((result, fee_lamports)) => {
                let (price, qty, side) = fill_values(intent, &result)?;
                let ts = TimestampMs::now();
                self.publish(
                    bus,
                    ExecutionEvent::Acknowledged {
                        order_id: intent.id,
                        venue: Exchange::Jupiter,
                        ts,
                    },
                )
                .await;
                self.publish(
                    bus,
                    ExecutionEvent::Fill(FillEvent {
                        execution_id: Uuid::new_v4(),
                        order_id: intent.id,
                        client_order_id: intent.id.to_string(),
                        venue: Exchange::Jupiter,
                        symbol: intent.symbol.clone(),
                        side,
                        price,
                        qty,
                        fee: lamports_to_sol(fee_lamports),
                        fee_currency: "SOL".into(),
                        exchange_ts: ts,
                        event_ts: ts,
                    }),
                )
                .await;
                Ok(ActionResult {
                    signature: result.signature,
                    confirmed: true,
                    total_input_amount: result.total_input_amount,
                    total_output_amount: result.total_output_amount,
                    network_fee_lamports: fee_lamports,
                })
            }
            Err(error) => {
                if !matches!(error, SolanaExecError::OutcomeUnknown { .. }) {
                    self.publish(
                        bus,
                        ExecutionEvent::Rejected {
                            order_id: intent.id,
                            venue: Exchange::Jupiter,
                            reason: error.to_string(),
                            ts: TimestampMs::now(),
                        },
                    )
                    .await;
                }
                Err(error)
            }
        }
    }

    async fn execute_inner<F, Fut>(
        &self,
        intent: &OrderIntent,
        before_submit: F,
    ) -> Result<(JupiterExecution, u64), SolanaExecError>
    where
        F: FnOnce(Uuid, &str) -> Fut,
        Fut: Future<Output = Result<(), String>>,
    {
        let slippage = intent.slippage_bps.to_string();
        let order = self
            .request_order(
                &intent.token_in_mint,
                &intent.token_out_mint,
                intent.amount_in,
                Some(&self.payer_pubkey_base58),
                Some(&slippage),
            )
            .await?;
        let in_amount = parse_amount(&order.in_amount, "Jupiter inAmount")?;
        let threshold = parse_amount(
            order
                .other_amount_threshold
                .as_deref()
                .ok_or_else(|| SolanaExecError::Jupiter("missing output threshold".into()))?,
            "Jupiter otherAmountThreshold",
        )?;
        if in_amount != intent.amount_in || threshold < intent.min_amount_out {
            return Err(SolanaExecError::Jupiter(
                "quote does not meet the intent's input or minimum-output bounds".into(),
            ));
        }
        let transaction = order
            .transaction
            .as_deref()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| {
                SolanaExecError::Jupiter(
                    order
                        .error_message
                        .unwrap_or_else(|| "Jupiter returned no transaction".into()),
                )
            })?;
        let signed = self.sign_transaction(
            &BASE64
                .decode(transaction)
                .map_err(|error| SolanaExecError::Decode(error.to_string()))?,
        )?;
        let signed_transaction_data: VersionedTransaction = bincode::deserialize(&signed)
            .map_err(|error| SolanaExecError::Decode(error.to_string()))?;
        let signature = signed_transaction_data
            .signatures
            .first()
            .map(ToString::to_string)
            .ok_or_else(|| SolanaExecError::Decode("signed transaction has no signature".into()))?;
        before_submit(intent.id, &signature)
            .await
            .map_err(SolanaExecError::Persistence)?;
        let signed_transaction = BASE64.encode(signed);
        let execute_url = format!("{}/execute", self.cfg.jupiter_base);
        let request = self
            .http
            .post(execute_url)
            .header("x-api-key", self.api_key()?)
            .json(&json!({
                "signedTransaction": signed_transaction,
                "requestId": order.request_id,
            }));
        let response = request
            .send()
            .await
            .map_err(|_| unknown_outcome(intent.id, &signature))?;
        if response.status().is_server_error() {
            return Err(unknown_outcome(intent.id, &signature));
        }
        let response = response
            .error_for_status()
            .map_err(|error| SolanaExecError::Http(error.to_string()))?;
        let response: JupiterExecutionResponse = response
            .json()
            .await
            .map_err(|_| unknown_outcome(intent.id, &signature))?;
        if response.status != "Success" || response.code != 0 {
            return Err(SolanaExecError::Jupiter(
                response
                    .error
                    .clone()
                    .unwrap_or_else(|| format!("execution failed with code {}", response.code)),
            ));
        }
        let input = parse_amount(&response.total_input_amount, "Jupiter totalInputAmount")
            .map_err(|_| unknown_outcome(intent.id, &signature))?;
        let output = parse_amount(&response.total_output_amount, "Jupiter totalOutputAmount")
            .map_err(|_| unknown_outcome(intent.id, &signature))?;
        if input != intent.amount_in
            || output < intent.min_amount_out
            || response.signature != signature
        {
            return Err(unknown_outcome(intent.id, &signature));
        }
        let execution = JupiterExecution {
            signature: response.signature,
            total_input_amount: input,
            total_output_amount: output,
        };
        let rpc_fee = self.transaction_fee_lamports(&execution.signature).await;
        let estimated_fee = order
            .signature_fee_lamports
            .unwrap_or_default()
            .saturating_add(order.priority_fee_lamports.unwrap_or_default());
        Ok((execution, rpc_fee.unwrap_or(estimated_fee)))
    }

    async fn request_order(
        &self,
        input_mint: &str,
        output_mint: &str,
        amount: u64,
        taker: Option<&str>,
        slippage_bps: Option<&str>,
    ) -> Result<JupiterOrder, SolanaExecError> {
        let mut request = self
            .http
            .get(format!("{}/order", self.cfg.jupiter_base))
            .header("x-api-key", self.api_key()?)
            .query(&[("inputMint", input_mint), ("outputMint", output_mint)])
            .query(&[
                ("amount", amount.to_string()),
                ("maxSupportedTransactionVersion", "0".to_owned()),
            ]);
        if let Some(taker) = taker {
            request = request.query(&[("taker", taker)]);
        }
        if let Some(slippage_bps) = slippage_bps {
            request = request.query(&[("slippageBps", slippage_bps)]);
        }
        request
            .send()
            .await
            .map_err(|error| SolanaExecError::Http(error.to_string()))?
            .error_for_status()
            .map_err(|error| SolanaExecError::Http(error.to_string()))?
            .json()
            .await
            .map_err(|error| SolanaExecError::Jupiter(error.to_string()))
    }

    async fn transaction_fee_lamports(&self, signature: &str) -> Option<u64> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "getTransaction",
            "params": [
                signature,
                {
                    "encoding": "json",
                    "commitment": "confirmed",
                    "maxSupportedTransactionVersion": 0,
                },
            ],
        });
        let request = self.rpc(&body);
        tokio::time::timeout(Duration::from_secs(3), request)
            .await
            .ok()?
            .ok()?
            .pointer("/result/meta/fee")
            .and_then(Value::as_u64)
    }

    async fn rpc(&self, body: &Value) -> Result<Value, SolanaExecError> {
        let value: Value = self
            .http
            .post(&self.cfg.rpc_url)
            .json(body)
            .send()
            .await
            .map_err(|error| SolanaExecError::Http(error.to_string()))?
            .error_for_status()
            .map_err(|error| SolanaExecError::Http(error.to_string()))?
            .json()
            .await
            .map_err(|error| SolanaExecError::Rpc(error.to_string()))?;
        if let Some(error) = value.get("error") {
            return Err(SolanaExecError::Rpc(error.to_string()));
        }
        Ok(value)
    }

    async fn publish(&self, bus: &EventBus, event: ExecutionEvent) {
        let result = bus.execution().publish_blocking(event).await;
        if !result.is_ok() {
            tracing::error!(?result, "execution event could not be published");
        }
    }

    fn api_key(&self) -> Result<&str, SolanaExecError> {
        self.cfg
            .jupiter_api_key
            .as_deref()
            .map(String::as_str)
            .ok_or(SolanaExecError::Credential("AEGIS_SOLANA_JUPITER_API_KEY"))
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JupiterOrder {
    request_id: String,
    transaction: Option<String>,
    in_amount: String,
    out_amount: String,
    other_amount_threshold: Option<String>,
    signature_fee_lamports: Option<u64>,
    priority_fee_lamports: Option<u64>,
    error_message: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct JupiterExecutionResponse {
    status: String,
    code: i64,
    signature: String,
    total_input_amount: String,
    total_output_amount: String,
    error: Option<String>,
}

#[derive(Debug)]
struct JupiterExecution {
    signature: String,
    total_input_amount: u64,
    total_output_amount: u64,
}

fn validate_intent(intent: &OrderIntent, max_slippage_bps: u16) -> Result<(), SolanaExecError> {
    let buy_sol = intent.token_in_mint == USDC_MINT && intent.token_out_mint == WSOL_MINT;
    let sell_sol = intent.token_in_mint == WSOL_MINT && intent.token_out_mint == USDC_MINT;
    if intent.market.program != SolanaProgram::JupiterV6
        || intent.symbol.as_str() != SOL_USDC_SYMBOL
        || !((buy_sol && intent.side == Side::Bid) || (sell_sol && intent.side == Side::Ask))
        || intent.amount_in == 0
        || intent.min_amount_out == 0
        || intent.slippage_bps > u32::from(max_slippage_bps)
        || intent.ttl_secs == 0
    {
        return Err(SolanaExecError::InvalidConfig(
            "intent must be a bounded Jupiter SOL/USDC swap".into(),
        ));
    }
    Ok(())
}

fn fill_values(
    intent: &OrderIntent,
    execution: &JupiterExecution,
) -> Result<(Price, Qty, Side), SolanaExecError> {
    let input = execution.total_input_amount;
    let output = execution.total_output_amount;
    let (base_qty, quote_qty, side) = if intent.token_in_mint == USDC_MINT {
        (output, input, Side::Bid)
    } else {
        (input, output, Side::Ask)
    };
    let qty = Decimal::from(base_qty) / Decimal::from(1_000_000_000u64);
    let quote = Decimal::from(quote_qty) / Decimal::from(1_000_000u64);
    if qty <= Decimal::ZERO || quote <= Decimal::ZERO {
        return Err(SolanaExecError::Jupiter(
            "successful swap returned non-positive fill amounts".into(),
        ));
    }
    Ok((quote / qty, qty, side))
}

fn lamports_to_sol(lamports: u64) -> Amount {
    Decimal::from(lamports) / Decimal::from(1_000_000_000u64)
}

fn unknown_outcome(order_id: Uuid, signature: &str) -> SolanaExecError {
    SolanaExecError::OutcomeUnknown {
        order_id,
        signature: signature.to_owned(),
    }
}

fn parse_amount(value: &str, field: &'static str) -> Result<u64, SolanaExecError> {
    value
        .parse()
        .map_err(|_| SolanaExecError::Jupiter(format!("{field} is not a valid integer")))
}

fn required_env(name: &'static str) -> Result<String, SolanaExecError> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
        .ok_or(SolanaExecError::Credential(name))
}

fn nonempty_env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_owned())
        .filter(|value| !value.is_empty())
}

fn env_bool(name: &'static str, default: bool) -> Result<bool, SolanaExecError> {
    match nonempty_env(name) {
        None => Ok(default),
        Some(value) => match value.to_ascii_lowercase().as_str() {
            "1" | "true" => Ok(true),
            "0" | "false" => Ok(false),
            _ => Err(SolanaExecError::InvalidConfig(format!(
                "{name} must be true or false"
            ))),
        },
    }
}

fn require_url_scheme(
    url: &str,
    allowed_schemes: &[&str],
    name: &'static str,
) -> Result<(), SolanaExecError> {
    if allowed_schemes.iter().any(|scheme| url.starts_with(scheme))
        && !url.contains('@')
        && !url.contains('#')
    {
        Ok(())
    } else {
        Err(SolanaExecError::InvalidConfig(format!(
            "{name} must use a supported TLS URL without embedded credentials"
        )))
    }
}

fn decode_key(raw: &str) -> Result<SigningKey, SolanaExecError> {
    let raw = raw.trim();
    let decoded = if let Some(hex) = raw.strip_prefix("0x").or_else(|| {
        ((raw.len() == 64 || raw.len() == 128) && raw.chars().all(|c| c.is_ascii_hexdigit()))
            .then_some(raw)
    }) {
        if hex.len() % 2 != 0 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return Err(SolanaExecError::Credential("AEGIS_SOLANA_PRIVATE_KEY"));
        }
        let mut bytes = Zeroizing::new(Vec::with_capacity(hex.len() / 2));
        for pair in hex.as_bytes().chunks(2) {
            let digits = std::str::from_utf8(pair)
                .map_err(|_| SolanaExecError::Credential("AEGIS_SOLANA_PRIVATE_KEY"))?;
            bytes.push(
                u8::from_str_radix(digits, 16)
                    .map_err(|_| SolanaExecError::Credential("AEGIS_SOLANA_PRIVATE_KEY"))?,
            );
        }
        bytes
    } else {
        Zeroizing::new(
            bs58::decode(raw)
                .into_vec()
                .map_err(|_| SolanaExecError::Credential("AEGIS_SOLANA_PRIVATE_KEY"))?,
        )
    };
    if decoded.len() != 32 && decoded.len() != 64 {
        return Err(SolanaExecError::Credential("AEGIS_SOLANA_PRIVATE_KEY"));
    }
    let mut seed = [0u8; 32];
    seed.copy_from_slice(&decoded[..32]);
    let key = SigningKey::from_bytes(&seed);
    seed.zeroize();
    if decoded.len() == 64 && decoded[32..] != key.verifying_key().to_bytes() {
        return Err(SolanaExecError::Credential("AEGIS_SOLANA_PRIVATE_KEY"));
    }
    Ok(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lq_solana_types::SolanaMarketId;
    use solana_message::Message;
    use solana_message::VersionedMessage;

    fn executor(enabled: bool) -> SolanaLiveExecutor {
        let cfg = SolanaConfig {
            live_enabled: enabled,
            jupiter_api_key: Some(Zeroizing::new("test-key".to_owned())),
            ..SolanaConfig::default()
        };
        SolanaLiveExecutor::new(cfg, SigningKey::from_bytes(&[5u8; 32]))
    }

    fn intent() -> OrderIntent {
        OrderIntent::new(
            SolanaMarketId::new(SolanaProgram::JupiterV6, "jupiter-v2"),
            Side::Bid,
            USDC_MINT,
            WSOL_MINT,
            1_000_000,
            1,
        )
        .with_slippage_bps(50)
        .with_ttl_secs(30)
    }

    #[test]
    fn key_decoder_requires_a_valid_seed_or_matching_keypair() {
        let seed = [9u8; 32];
        let mut pair = seed.to_vec();
        pair.extend_from_slice(&SigningKey::from_bytes(&seed).verifying_key().to_bytes());
        assert_eq!(
            decode_key(&bs58::encode(seed).into_string())
                .unwrap()
                .to_bytes(),
            seed
        );
        assert_eq!(
            decode_key(&bs58::encode(pair).into_string())
                .unwrap()
                .to_bytes(),
            seed
        );
        assert!(decode_key(&bs58::encode([1u8; 64]).into_string()).is_err());
        let hex_seed = seed
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        assert_eq!(decode_key(&hex_seed).unwrap().to_bytes(), seed);
        assert!(decode_key("0x01").is_err());
        assert!(decode_key(&format!("0x{}", "a".repeat(63))).is_err());
    }

    #[test]
    fn signing_checks_fee_payer_and_preserves_message() {
        let ex = executor(true);
        let message = Message::new(&[], Some(&ex.payer_pubkey));
        let tx = VersionedTransaction {
            signatures: vec![Signature::default()],
            message: VersionedMessage::Legacy(message),
        };
        let bytes = bincode::serialize(&tx).unwrap();
        let signed = ex.sign_transaction(&bytes).unwrap();
        let signed: VersionedTransaction = bincode::deserialize(&signed).unwrap();
        assert_ne!(signed.signatures[0], Signature::default());
        assert_eq!(signed.message, tx.message);

        let wrong_payer = Message::new(&[], Some(&Pubkey::new_unique()));
        let wrong = VersionedTransaction {
            signatures: vec![Signature::default()],
            message: VersionedMessage::Legacy(wrong_payer),
        };
        assert!(matches!(
            ex.sign_transaction(&bincode::serialize(&wrong).unwrap()),
            Err(SolanaExecError::WrongPayer)
        ));
    }

    #[tokio::test]
    async fn disabled_executor_never_attempts_live_orders() {
        let ex = executor(false);
        assert!(!ex.live_enabled());
        assert!(matches!(
            ex.execute(&intent(), &EventBus::new()).await,
            Err(SolanaExecError::Disabled)
        ));
    }

    #[test]
    fn only_bounded_sol_usdc_jupiter_intents_are_accepted() {
        let mut order = intent();
        order.token_out_mint = "11111111111111111111111111111111".into();
        assert!(validate_intent(&order, 50).is_err());
        assert!(validate_intent(&intent(), 50).is_ok());
    }

    #[test]
    fn fill_values_use_executed_amounts_not_estimates() {
        let execution = JupiterExecution {
            signature: "signature".into(),
            total_input_amount: 2_000_000,
            total_output_amount: 1_000_000_000,
        };
        let (price, qty, side) = fill_values(&intent(), &execution).unwrap();
        assert_eq!(price, Decimal::from(2));
        assert_eq!(qty, Decimal::ONE);
        assert_eq!(side, Side::Bid);
    }
}
