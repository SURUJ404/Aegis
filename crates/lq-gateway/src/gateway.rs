//! The signed-order gateway: authentication, edge validation, rate limits and
//! sequencer submission.
//!
//! The gateway is the only client-facing write path. It performs every check
//! that must happen *before* an order enters the ordered log:
//!
//! 1. client lookup + Ed25519 signature verification;
//! 2. logical timestamp window (no future/garbage time);
//! 3. per-client rate limit;
//! 4. strictly increasing nonce (replay protection);
//! 5. schema validation (quantity/price scales, ids, expiry, reserved accounts);
//! 6. mapping to an [`EntryPayload`] and handoff to the sequencer sink.
//!
//! Check (5) is intentionally separate from the margin checks inside
//! `lq-perps`: the gateway rejects malformed input at the edge, while the state
//! machine remains the authority on margin and risk. A rejected command never
//! reaches the WAL.

use std::collections::BTreeMap;

use ed25519_dalek::VerifyingKey;
use lq_sequencer::entry::{EntryPayload, MarketId, PlaceOrderCmd};
use lq_types::OrderType;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::limits::{NonceTracker, RateLimitConfig, RateLimiter};
use crate::order::{
    verifying_key_from_base64, verifying_key_from_hex, GatewayCommand, SignedCommand,
};

/// Reserved insurance-ledger subaccount id (mirrors `lq-perps`).
const INSURANCE_SUBACCOUNT: u64 = u64::MAX;

/// Gateway policy. All limits are part of the edge contract and configurable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GatewayConfig {
    /// Maximum tolerated client clock lag behind the gateway clock.
    pub max_clock_skew_ms: u64,
    /// Order quantity cap at the edge (`0` = defer entirely to margin rules).
    pub max_order_qty: Decimal,
    /// Maximum decimal scale accepted for prices and quantities.
    pub max_scale: u32,
    /// Maximum client-order-id length.
    pub max_client_order_id_len: usize,
    /// Maximum accepted order TTL (`0` = no cap; expiry still must be future).
    pub max_order_ttl_ms: u64,
    /// Per-client request quota.
    pub rate_limit: RateLimitConfig,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            max_clock_skew_ms: 5_000,
            max_order_qty: Decimal::ZERO,
            // Matches the margin machine's `PRICE_SCALE` ceiling.
            max_scale: 9,
            max_client_order_id_len: 64,
            max_order_ttl_ms: 0,
            rate_limit: RateLimitConfig::default(),
        }
    }
}

/// Stable rejection codes (wire contract for clients and metrics).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatewayError {
    UnknownClient,
    MalformedSignature,
    InvalidSignature,
    TimestampInFuture,
    TimestampStale,
    RateLimited,
    NonceReplay,
    InvalidOrderId,
    InvalidClientOrderId,
    InvalidQuantity,
    InvalidPrice,
    InvalidExpiration,
    ReservedSubaccount,
    SinkRejected,
}

impl GatewayError {
    pub fn code(self) -> &'static str {
        match self {
            Self::UnknownClient => "unknown_client",
            Self::MalformedSignature => "malformed_signature",
            Self::InvalidSignature => "invalid_signature",
            Self::TimestampInFuture => "timestamp_in_future",
            Self::TimestampStale => "timestamp_stale",
            Self::RateLimited => "rate_limited",
            Self::NonceReplay => "nonce_replay",
            Self::InvalidOrderId => "invalid_order_id",
            Self::InvalidClientOrderId => "invalid_client_order_id",
            Self::InvalidQuantity => "invalid_quantity",
            Self::InvalidPrice => "invalid_price",
            Self::InvalidExpiration => "invalid_expiration",
            Self::ReservedSubaccount => "reserved_subaccount",
            Self::SinkRejected => "sink_rejected",
        }
    }
}

impl std::fmt::Display for GatewayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.code())
    }
}

impl std::error::Error for GatewayError {}

/// A validated, authenticated command ready for the sequencer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AdmittedCommand {
    pub client_id: String,
    pub market: MarketId,
    pub ts_ms: u64,
    pub payload: EntryPayload,
}

/// Receipt returned to the client after the sink accepted the command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayReceipt {
    pub global_seq: u64,
}

/// Sequencer handoff. Implemented by the gateway server over a live
/// `Sequencer<PerpsState>`; tests use a closure.
pub trait CommandSink {
    fn submit(
        &mut self,
        market: MarketId,
        ts_ms: u64,
        payload: EntryPayload,
    ) -> Result<u64, String>;
}

impl<F> CommandSink for F
where
    F: FnMut(MarketId, u64, EntryPayload) -> Result<u64, String>,
{
    fn submit(
        &mut self,
        market: MarketId,
        ts_ms: u64,
        payload: EntryPayload,
    ) -> Result<u64, String> {
        self(market, ts_ms, payload)
    }
}

/// Monotonic gateway counters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayStats {
    pub admitted: u64,
    pub rejected_unknown_client: u64,
    pub rejected_signature: u64,
    pub rejected_timestamp: u64,
    pub rejected_rate_limit: u64,
    pub rejected_nonce: u64,
    pub rejected_schema: u64,
    pub sink_errors: u64,
}

/// Public-key registry keyed by stable client id.
#[derive(Debug, Default)]
pub struct KeyRegistry {
    keys: BTreeMap<String, VerifyingKey>,
}

impl KeyRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, client_id: impl Into<String>, key: VerifyingKey) {
        self.keys.insert(client_id.into(), key);
    }

    pub fn register_hex(&mut self, client_id: impl Into<String>, hex: &str) -> bool {
        match verifying_key_from_hex(hex) {
            Some(key) => {
                self.register(client_id, key);
                true
            }
            None => false,
        }
    }

    pub fn register_base64(&mut self, client_id: impl Into<String>, b64: &str) -> bool {
        match verifying_key_from_base64(b64) {
            Some(key) => {
                self.register(client_id, key);
                true
            }
            None => false,
        }
    }

    pub fn get(&self, client_id: &str) -> Option<&VerifyingKey> {
        self.keys.get(client_id)
    }

    pub fn remove(&mut self, client_id: &str) -> Option<VerifyingKey> {
        self.keys.remove(client_id)
    }

    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

/// The gateway state machine (single-threaded; wrap in a mutex at the server).
#[derive(Debug)]
pub struct OrderGateway {
    cfg: GatewayConfig,
    keys: KeyRegistry,
    limiter: RateLimiter,
    nonces: NonceTracker,
    stats: GatewayStats,
}

impl OrderGateway {
    pub fn new(cfg: GatewayConfig) -> Self {
        Self {
            cfg,
            keys: KeyRegistry::new(),
            limiter: RateLimiter::new(),
            nonces: NonceTracker::new(),
            stats: GatewayStats::default(),
        }
    }

    pub fn with_registry(cfg: GatewayConfig, keys: KeyRegistry) -> Self {
        let mut gw = Self::new(cfg);
        gw.keys = keys;
        gw
    }

    pub fn config(&self) -> GatewayConfig {
        self.cfg
    }

    pub fn keys(&self) -> &KeyRegistry {
        &self.keys
    }

    pub fn keys_mut(&mut self) -> &mut KeyRegistry {
        &mut self.keys
    }

    pub fn stats(&self) -> GatewayStats {
        self.stats
    }

    pub fn last_nonce(&self, client_id: &str) -> Option<u64> {
        self.nonces.last(client_id)
    }

    /// Verify, limit and validate one command. Does not touch the sequencer.
    pub fn admit(
        &mut self,
        signed: &SignedCommand,
        now_ms: u64,
    ) -> Result<AdmittedCommand, GatewayError> {
        let Some(key) = self.keys.get(&signed.auth.client_id) else {
            self.stats.rejected_unknown_client += 1;
            return Err(GatewayError::UnknownClient);
        };

        // Signature first: nothing else is trusted until this passes.
        match signed.verify(key) {
            Ok(()) => {}
            Err(crate::order::SignatureError::Malformed) => {
                self.stats.rejected_signature += 1;
                return Err(GatewayError::MalformedSignature);
            }
            Err(crate::order::SignatureError::Invalid) => {
                self.stats.rejected_signature += 1;
                return Err(GatewayError::InvalidSignature);
            }
        }

        if signed.auth.ts_ms > now_ms.saturating_add(self.cfg.max_clock_skew_ms) {
            self.stats.rejected_timestamp += 1;
            return Err(GatewayError::TimestampInFuture);
        }
        if now_ms.saturating_sub(signed.auth.ts_ms) > self.cfg.max_clock_skew_ms {
            self.stats.rejected_timestamp += 1;
            return Err(GatewayError::TimestampStale);
        }

        if !self
            .limiter
            .check(&signed.auth.client_id, now_ms, self.cfg.rate_limit)
        {
            self.stats.rejected_rate_limit += 1;
            return Err(GatewayError::RateLimited);
        }
        if !self
            .nonces
            .accept(&signed.auth.client_id, signed.auth.nonce)
        {
            self.stats.rejected_nonce += 1;
            return Err(GatewayError::NonceReplay);
        }

        let mut payload = match self.validate(&signed.command, signed.auth.ts_ms) {
            Ok(payload) => payload,
            Err(err) => {
                self.stats.rejected_schema += 1;
                return Err(err);
            }
        };

        match &mut payload {
            EntryPayload::PlaceOrder(order) => order.owner = signed.auth.client_id.clone(),
            EntryPayload::ReplaceOrder { new, .. } => new.owner = signed.auth.client_id.clone(),
            _ => {}
        }

        Ok(AdmittedCommand {
            client_id: signed.auth.client_id.clone(),
            market: signed.market.clone(),
            ts_ms: signed.auth.ts_ms,
            payload,
        })
    }

    /// Admit then hand the command to the sequencer sink.
    pub fn submit<S: CommandSink>(
        &mut self,
        signed: &SignedCommand,
        now_ms: u64,
        sink: &mut S,
    ) -> Result<GatewayReceipt, GatewayError> {
        let admitted = self.admit(signed, now_ms)?;
        match sink.submit(admitted.market, admitted.ts_ms, admitted.payload) {
            Ok(global_seq) => {
                self.stats.admitted += 1;
                Ok(GatewayReceipt { global_seq })
            }
            Err(_) => {
                self.stats.sink_errors += 1;
                Err(GatewayError::SinkRejected)
            }
        }
    }

    fn validate(&self, command: &GatewayCommand, ts_ms: u64) -> Result<EntryPayload, GatewayError> {
        match command {
            GatewayCommand::Place { order } => {
                self.validate_order(order, ts_ms)?;
                Ok(EntryPayload::PlaceOrder(order.clone()))
            }
            GatewayCommand::Cancel { order_id } => {
                if order_id.is_nil() {
                    return Err(GatewayError::InvalidOrderId);
                }
                Ok(EntryPayload::CancelOrder {
                    order_id: *order_id,
                })
            }
            GatewayCommand::Replace { old_order_id, new } => {
                if old_order_id.is_nil() {
                    return Err(GatewayError::InvalidOrderId);
                }
                self.validate_order(new, ts_ms)?;
                Ok(EntryPayload::ReplaceOrder {
                    old_order_id: *old_order_id,
                    new: new.clone(),
                })
            }
        }
    }

    fn validate_order(&self, order: &PlaceOrderCmd, ts_ms: u64) -> Result<(), GatewayError> {
        if order.order_id.is_nil() {
            return Err(GatewayError::InvalidOrderId);
        }
        if order.client_order_id.is_empty()
            || order.client_order_id.len() > self.cfg.max_client_order_id_len
        {
            return Err(GatewayError::InvalidClientOrderId);
        }
        if order.quantity <= Decimal::ZERO
            || order.quantity.normalize().scale() > self.cfg.max_scale
        {
            return Err(GatewayError::InvalidQuantity);
        }
        if self.cfg.max_order_qty > Decimal::ZERO && order.quantity > self.cfg.max_order_qty {
            return Err(GatewayError::InvalidQuantity);
        }
        let needs_price = !matches!(order.order_type, OrderType::Market);
        match order.price {
            Some(price) => {
                if price <= Decimal::ZERO || price.normalize().scale() > self.cfg.max_scale {
                    return Err(GatewayError::InvalidPrice);
                }
            }
            None if needs_price => return Err(GatewayError::InvalidPrice),
            None => {}
        }
        if let Some(expiration) = order.expiration_ms {
            if expiration <= ts_ms {
                return Err(GatewayError::InvalidExpiration);
            }
            if self.cfg.max_order_ttl_ms > 0
                && expiration.saturating_sub(ts_ms) > self.cfg.max_order_ttl_ms
            {
                return Err(GatewayError::InvalidExpiration);
            }
        }
        if order.subaccount == Some(INSURANCE_SUBACCOUNT) {
            return Err(GatewayError::ReservedSubaccount);
        }
        Ok(())
    }
}

impl Default for OrderGateway {
    fn default() -> Self {
        Self::new(GatewayConfig::default())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
    use ed25519_dalek::{Signer, SigningKey};
    use lq_sequencer::entry::StpPolicy;
    use lq_types::{Exchange, Side, Symbol, TimeInForce};
    use uuid::Uuid;

    fn market() -> MarketId {
        MarketId::new(Exchange::Binance, "BTC-USDT".parse::<Symbol>().unwrap())
    }

    fn order() -> PlaceOrderCmd {
        PlaceOrderCmd {
            order_id: Uuid::from_u128(1),
            client_order_id: "c-1".into(),
            side: Side::Bid,
            order_type: OrderType::Limit,
            price: Some(Decimal::from(100)),
            quantity: Decimal::ONE,
            time_in_force: TimeInForce::Gtc,
            owner: String::new(),
            stp: StpPolicy::None,
            expiration_ms: None,
            subaccount: Some(1),
            reduce_only: false,
        }
    }

    fn signed(key: &SigningKey, nonce: u64, ts_ms: u64, command: GatewayCommand) -> SignedCommand {
        let mut cmd = SignedCommand {
            market: market(),
            auth: crate::order::AuthProof {
                client_id: "mm-1".into(),
                nonce,
                ts_ms,
                signature: String::new(),
            },
            command,
        };
        let sig = key.sign(&cmd.signing_bytes());
        cmd.auth.signature = BASE64.encode(sig.to_bytes());
        cmd
    }

    fn gateway(key: &SigningKey) -> OrderGateway {
        let mut gw = OrderGateway::new(GatewayConfig {
            rate_limit: RateLimitConfig {
                max_requests: 10,
                window_ms: 1_000,
            },
            ..Default::default()
        });
        gw.keys_mut().register("mm-1", key.verifying_key());
        gw
    }

    #[test]
    fn accepts_valid_place_and_forces_client_owner() {
        let key = SigningKey::from_bytes(&[5u8; 32]);
        let mut gw = gateway(&key);
        let mut o = order();
        o.owner = "spoofed".into();
        let cmd = signed(&key, 1, 1_000, GatewayCommand::Place { order: o });
        let admitted = gw.admit(&cmd, 1_001).unwrap();
        assert_eq!(admitted.market, market());
        assert_eq!(admitted.client_id, "mm-1");
        match admitted.payload {
            EntryPayload::PlaceOrder(p) => assert_eq!(p.owner, "mm-1"),
            _ => panic!("wrong payload"),
        }
    }

    #[test]
    fn rejects_unknown_client() {
        let key = SigningKey::from_bytes(&[5u8; 32]);
        let gw = OrderGateway::new(GatewayConfig::default());
        let mut gw = gw;
        let cmd = signed(&key, 1, 1_000, GatewayCommand::Place { order: order() });
        assert_eq!(gw.admit(&cmd, 1_000), Err(GatewayError::UnknownClient));
        assert_eq!(gw.stats().rejected_unknown_client, 1);
    }

    #[test]
    fn rejects_tampering() {
        let key = SigningKey::from_bytes(&[5u8; 32]);
        let mut gw = gateway(&key);
        let mut cmd = signed(&key, 1, 1_000, GatewayCommand::Place { order: order() });
        cmd.auth.nonce = 2;
        assert_eq!(gw.admit(&cmd, 1_000), Err(GatewayError::InvalidSignature));
    }

    #[test]
    fn rejects_stale_and_future_timestamps() {
        let key = SigningKey::from_bytes(&[5u8; 32]);
        let mut gw = gateway(&key);
        let old = signed(&key, 1, 1_000, GatewayCommand::Place { order: order() });
        assert_eq!(gw.admit(&old, 10_000), Err(GatewayError::TimestampStale));
        let future = signed(&key, 2, 20_000, GatewayCommand::Place { order: order() });
        assert_eq!(
            gw.admit(&future, 10_000),
            Err(GatewayError::TimestampInFuture)
        );
    }

    #[test]
    fn nonces_are_monotonic_and_replay_rejected() {
        let key = SigningKey::from_bytes(&[5u8; 32]);
        let mut gw = gateway(&key);
        let a = signed(&key, 1, 1_000, GatewayCommand::Place { order: order() });
        let b = signed(&key, 1, 1_001, GatewayCommand::Place { order: order() });
        assert!(gw.admit(&a, 1_000).is_ok());
        assert_eq!(gw.admit(&b, 1_001), Err(GatewayError::NonceReplay));
    }

    #[test]
    fn rate_limit_exhaustion_rejects() {
        let key = SigningKey::from_bytes(&[5u8; 32]);
        let mut gw = OrderGateway::new(GatewayConfig {
            rate_limit: RateLimitConfig {
                max_requests: 1,
                window_ms: 100,
            },
            ..Default::default()
        });
        gw.keys_mut().register("mm-1", key.verifying_key());
        let a = signed(&key, 1, 1_000, GatewayCommand::Place { order: order() });
        let b = signed(&key, 2, 1_001, GatewayCommand::Place { order: order() });
        assert!(gw.admit(&a, 1_000).is_ok());
        assert_eq!(gw.admit(&b, 1_001), Err(GatewayError::RateLimited));
    }

    #[test]
    fn schema_validation_rejects_bad_inputs() {
        let key = SigningKey::from_bytes(&[5u8; 32]);
        let mut gw = gateway(&key);

        let mut zero = order();
        zero.quantity = Decimal::ZERO;
        let cmd = signed(&key, 1, 1_000, GatewayCommand::Place { order: zero });
        assert_eq!(gw.admit(&cmd, 1_000), Err(GatewayError::InvalidQuantity));

        let mut no_price = order();
        no_price.price = None;
        let cmd = signed(&key, 2, 1_000, GatewayCommand::Place { order: no_price });
        assert_eq!(gw.admit(&cmd, 1_000), Err(GatewayError::InvalidPrice));

        let mut expired = order();
        expired.expiration_ms = Some(999);
        let cmd = signed(&key, 3, 1_000, GatewayCommand::Place { order: expired });
        assert_eq!(gw.admit(&cmd, 1_000), Err(GatewayError::InvalidExpiration));

        let mut insurance = order();
        insurance.subaccount = Some(INSURANCE_SUBACCOUNT);
        let cmd = signed(&key, 4, 1_000, GatewayCommand::Place { order: insurance });
        assert_eq!(gw.admit(&cmd, 1_000), Err(GatewayError::ReservedSubaccount));
    }

    #[test]
    fn submit_hands_off_to_sink_with_sequence() {
        let key = SigningKey::from_bytes(&[5u8; 32]);
        let mut gw = gateway(&key);
        let cmd = signed(&key, 1, 1_000, GatewayCommand::Place { order: order() });
        let mut seen = None;
        let mut sink = |_market: MarketId, _ts: u64, payload: EntryPayload| {
            seen = Some(payload);
            Ok(42)
        };
        let receipt = gw.submit(&cmd, 1_000, &mut sink).unwrap();
        assert_eq!(receipt.global_seq, 42);
        assert!(matches!(seen, Some(EntryPayload::PlaceOrder(_))));
        assert_eq!(gw.stats().admitted, 1);
    }

    #[test]
    fn cancel_and_replace_are_mapped() {
        let key = SigningKey::from_bytes(&[5u8; 32]);
        let mut gw = gateway(&key);
        let id = Uuid::from_u128(9);
        let cancel = signed(&key, 1, 1_000, GatewayCommand::Cancel { order_id: id });
        assert!(matches!(
            gw.admit(&cancel, 1_000).unwrap().payload,
            EntryPayload::CancelOrder { order_id } if order_id == id
        ));
        let replace = signed(
            &key,
            2,
            1_000,
            GatewayCommand::Replace {
                old_order_id: id,
                new: Box::new(order()),
            },
        );
        assert!(matches!(
            gw.admit(&replace, 1_000).unwrap().payload,
            EntryPayload::ReplaceOrder { .. }
        ));
    }

    #[test]
    fn qty_cap_is_enforced() {
        let key = SigningKey::from_bytes(&[5u8; 32]);
        let mut gw = OrderGateway::new(GatewayConfig {
            max_order_qty: Decimal::new(5, 1),
            ..Default::default()
        });
        gw.keys_mut().register("mm-1", key.verifying_key());
        let cmd = signed(&key, 1, 1_000, GatewayCommand::Place { order: order() });
        assert_eq!(gw.admit(&cmd, 1_000), Err(GatewayError::InvalidQuantity));
    }

    #[test]
    fn registry_hex_and_base64() {
        let key = SigningKey::from_bytes(&[8u8; 32]);
        let mut reg = KeyRegistry::new();
        let hex = key
            .verifying_key()
            .to_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        assert!(reg.register_hex("a", &hex));
        let b64 = BASE64.encode(key.verifying_key().to_bytes());
        assert!(reg.register_base64("b", &b64));
        assert_eq!(reg.len(), 2);
        assert!(reg.get("a").is_some());
        assert!(!reg.register_hex("c", "nope"));
    }
}
