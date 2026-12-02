//! Signed client commands and canonical signing bytes.
//!
//! A client signs a deterministic binary encoding of the command with its
//! Ed25519 key. The signature covers the client id, market, nonce, timestamp
//! and the command body, so a captured envelope cannot be replayed, retargeted
//! to another market, or mutated without invalidating the signature.
//!
//! The encoding is JSON with a fixed field order. It is deliberately simple
//! (and therefore reviewable); switching to a binary codec later only requires
//! changing [`SignedCommand::signing_bytes`] on both sides.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use ed25519_dalek::{Signature, Verifier, VerifyingKey};
use lq_sequencer::entry::{MarketId, PlaceOrderCmd};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A client command accepted by the order gateway.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum GatewayCommand {
    Place {
        order: PlaceOrderCmd,
    },
    Cancel {
        order_id: Uuid,
    },
    Replace {
        old_order_id: Uuid,
        new: Box<PlaceOrderCmd>,
    },
}

/// Authentication envelope attached to every client command.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthProof {
    /// Stable client identity registered in the key registry.
    pub client_id: String,
    /// Strictly increasing per-client number (replay protection).
    pub nonce: u64,
    /// Client logical time; validated against the gateway clock.
    pub ts_ms: u64,
    /// Base64 Ed25519 signature over [`SignedCommand::signing_bytes`].
    pub signature: String,
}

/// A command plus its authentication proof.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedCommand {
    pub market: MarketId,
    #[serde(flatten)]
    pub auth: AuthProof,
    pub command: GatewayCommand,
}

#[derive(Serialize)]
struct Canonical<'a> {
    version: u8,
    domain: &'static str,
    client_id: &'a str,
    market: &'a MarketId,
    nonce: u64,
    ts_ms: u64,
    command: &'a GatewayCommand,
}

impl SignedCommand {
    /// Canonical bytes that are signed and verified. `version`/`domain` keep
    /// signatures from being reused by another protocol or chain.
    pub fn signing_bytes(&self) -> Vec<u8> {
        serde_json::to_vec(&Canonical {
            version: 1,
            domain: "aegis.order.v1",
            client_id: &self.auth.client_id,
            market: &self.market,
            nonce: self.auth.nonce,
            ts_ms: self.auth.ts_ms,
            command: &self.command,
        })
        .expect("canonical order serialization cannot fail")
    }

    /// Verify the detached signature against a registered public key.
    pub fn verify(&self, key: &VerifyingKey) -> Result<(), SignatureError> {
        let raw = BASE64
            .decode(self.auth.signature.as_bytes())
            .map_err(|_| SignatureError::Malformed)?;
        let sig = Signature::from_slice(&raw).map_err(|_| SignatureError::Malformed)?;
        key.verify(&self.signing_bytes(), &sig)
            .map_err(|_| SignatureError::Invalid)
    }
}

/// Signature verification failures (collapsed into stable gateway codes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignatureError {
    Malformed,
    Invalid,
}

/// Parse a verifier from a 32-byte public key encoded as hex.
pub fn verifying_key_from_hex(hex: &str) -> Option<VerifyingKey> {
    let bytes = decode_hex(hex)?;
    let arr: [u8; 32] = bytes.try_into().ok()?;
    VerifyingKey::from_bytes(&arr).ok()
}

/// Parse a verifier from a Base64-encoded public key.
pub fn verifying_key_from_base64(b64: &str) -> Option<VerifyingKey> {
    let bytes = BASE64.decode(b64.as_bytes()).ok()?;
    let arr: [u8; 32] = bytes.try_into().ok()?;
    VerifyingKey::from_bytes(&arr).ok()
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    let s = s.trim().trim_start_matches("0x");
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() / 2);
    let bytes = s.as_bytes();
    for i in (0..bytes.len()).step_by(2) {
        let hi = (bytes[i] as char).to_digit(16)?;
        let lo = (bytes[i + 1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    use ed25519_dalek::{Signer, SigningKey};
    use lq_sequencer::entry::PlaceOrderCmd;
    use lq_types::Exchange;

    fn command(client: &str) -> SignedCommand {
        SignedCommand {
            market: MarketId::new(Exchange::Binance, "BTC-USDT".parse().unwrap()),
            auth: AuthProof {
                client_id: client.into(),
                nonce: 7,
                ts_ms: 1_000,
                signature: String::new(),
            },
            command: GatewayCommand::Place {
                order: PlaceOrderCmd::default(),
            },
        }
    }

    #[test]
    fn signs_and_verifies_fixed_bytes() {
        let key = SigningKey::from_bytes(&[3u8; 32]);
        let mut cmd = command("mm-1");
        let sig = key.sign(&cmd.signing_bytes());
        cmd.auth.signature = BASE64.encode(sig.to_bytes());
        assert!(cmd.verify(&key.verifying_key()).is_ok());

        // Any covered field invalidates the signature.
        let mut tampered = cmd.clone();
        tampered.auth.nonce += 1;
        assert_eq!(
            tampered.verify(&key.verifying_key()),
            Err(SignatureError::Invalid)
        );
    }

    #[test]
    fn canonical_bytes_are_stable_and_include_market() {
        let a = command("mm-1");
        let b = command("mm-1");
        assert_eq!(a.signing_bytes(), b.signing_bytes());

        let mut other = command("mm-1");
        other.market = MarketId::new(Exchange::Binance, "ETH-USDT".parse().unwrap());
        assert_ne!(a.signing_bytes(), other.signing_bytes());
    }

    #[test]
    fn parses_public_keys() {
        let key = SigningKey::from_bytes(&[9u8; 32]);
        let hex = key
            .verifying_key()
            .to_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>();
        assert_eq!(
            verifying_key_from_hex(&hex).unwrap().to_bytes(),
            key.verifying_key().to_bytes()
        );
        let b64 = BASE64.encode(key.verifying_key().to_bytes());
        assert_eq!(
            verifying_key_from_base64(&b64).unwrap().to_bytes(),
            key.verifying_key().to_bytes()
        );
        assert!(verifying_key_from_hex("zz").is_none());
    }

    #[test]
    fn rejects_garbage_signature() {
        let key = SigningKey::from_bytes(&[1u8; 32]);
        let mut cmd = command("mm-1");
        cmd.auth.signature = "not-base64!".into();
        assert_eq!(
            cmd.verify(&key.verifying_key()),
            Err(SignatureError::Malformed)
        );
    }
}
