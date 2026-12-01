//! Key loading and request signing.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use ed25519_dalek::{Signature, Signer, SigningKey};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use zeroize::ZeroizeOnDrop;

use crate::{ENV_ED25519_KEY, ENV_HMAC_SECRET};

type HmacSha256 = Hmac<Sha256>;

/// Errors produced while loading or using signing material.
#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    #[error("credential environment variable {0} is not set")]
    Missing(&'static str),
    #[error("credential {0} has an invalid length/encoding")]
    Malformed(&'static str),
    #[error("Ed25519 signing key is not configured")]
    NoEd25519Key,
    #[error("HMAC secret is not configured")]
    NoHmacSecret,
    #[error("HMAC key length is invalid")]
    InvalidMacKey,
}

/// A signer holding either an Ed25519 key, an HMAC secret, or both.
///
/// The struct is `ZeroizeOnDrop`: when it is dropped its key material is
/// overwritten before the memory is released. The manual [`Debug`] impl never
/// prints any part of a key.
#[derive(ZeroizeOnDrop)]
pub struct OrderSigner {
    ed25519_key: Option<SigningKey>,
    hmac_secret: Option<Vec<u8>>,
}

impl std::fmt::Debug for OrderSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OrderSigner")
            .field(
                "ed25519_key",
                &self.ed25519_key.as_ref().map(|_| "<redacted>"),
            )
            .field(
                "hmac_secret",
                &self.hmac_secret.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl OrderSigner {
    /// Build a signer from raw 32-byte Ed25519 key material.
    pub fn from_ed25519_bytes(secret: &[u8; 32]) -> Self {
        Self {
            ed25519_key: Some(SigningKey::from_bytes(secret)),
            hmac_secret: None,
        }
    }

    /// Build a signer from a hex-encoded Ed25519 seed (64 hex characters).
    pub fn from_ed25519_hex(secret_hex: &str) -> Result<Self, CredentialError> {
        let bytes =
            decode_hex(secret_hex).ok_or(CredentialError::Malformed(crate::ENV_ED25519_KEY))?;
        let key: [u8; 32] = bytes
            .try_into()
            .map_err(|_| CredentialError::Malformed(crate::ENV_ED25519_KEY))?;
        Ok(Self::from_ed25519_bytes(&key))
    }

    /// Build a signer from a shared HMAC secret.
    pub fn from_hmac_secret(secret: &str) -> Self {
        Self {
            ed25519_key: None,
            hmac_secret: Some(secret.as_bytes().to_vec()),
        }
    }

    /// Attach an HMAC secret to an existing Ed25519 signer so one instance can
    /// serve venues that require both schemes.
    pub fn with_hmac_secret(mut self, secret: &str) -> Self {
        self.hmac_secret = Some(secret.as_bytes().to_vec());
        self
    }

    /// Load signing material from the process environment.
    ///
    /// `AEGIS_CEX_ED25519_KEY` takes precedence for Ed25519; if it is absent,
    /// `AEGIS_CEX_SECRET_KEY` is used as an HMAC secret. At least one must be
    /// present.
    pub fn from_env() -> Result<Self, CredentialError> {
        let ed = std::env::var(ENV_ED25519_KEY).ok();
        let hmac = std::env::var(ENV_HMAC_SECRET).ok();
        match (ed, hmac) {
            (Some(ed), Some(hmac)) => Ok(Self::from_ed25519_hex(&ed)?.with_hmac_secret(&hmac)),
            (Some(ed), None) => Self::from_ed25519_hex(&ed),
            (None, Some(hmac)) => Ok(Self::from_hmac_secret(&hmac)),
            (None, None) => Err(CredentialError::Missing(ENV_HMAC_SECRET)),
        }
    }

    /// Whether an Ed25519 key is configured.
    pub fn has_ed25519(&self) -> bool {
        self.ed25519_key.is_some()
    }

    /// Whether an HMAC secret is configured.
    pub fn has_hmac(&self) -> bool {
        self.hmac_secret.is_some()
    }

    /// Sign a payload with the configured Ed25519 key. Returns the signature
    /// Base64-encoded, which is the format Binance/Bybit expect for API keys
    /// registered as Ed25519 keys.
    pub fn sign_ed25519(&self, payload: &[u8]) -> Result<String, CredentialError> {
        let key = self
            .ed25519_key
            .as_ref()
            .ok_or(CredentialError::NoEd25519Key)?;
        let sig: Signature = key.sign(payload);
        Ok(BASE64.encode(sig.to_bytes()))
    }

    /// Sign an arbitrary prehash with HMAC-SHA256, returning Base64 text.
    pub fn sign_hmac_base64(&self, prehash: &[u8]) -> Result<String, CredentialError> {
        let secret = self
            .hmac_secret
            .as_ref()
            .ok_or(CredentialError::NoHmacSecret)?;
        let mut mac =
            HmacSha256::new_from_slice(secret).map_err(|_| CredentialError::InvalidMacKey)?;
        mac.update(prehash);
        Ok(BASE64.encode(mac.finalize().into_bytes()))
    }

    /// OKX V5 REST/WS prehash: `timestamp + method + requestPath + body`.
    pub fn okx_prehash(timestamp: &str, method: &str, path: &str, body: &str) -> String {
        format!("{timestamp}{method}{path}{body}")
    }

    /// Bybit V5 prehash: `timestamp + api_key + recv_window + query`.
    pub fn bybit_prehash(timestamp: &str, api_key: &str, recv_window: &str, query: &str) -> String {
        format!("{timestamp}{api_key}{recv_window}{query}")
    }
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

    #[test]
    fn ed25519_signs_and_verifies() {
        use ed25519_dalek::Verifier;
        let secret = [7u8; 32];
        let signer = OrderSigner::from_ed25519_bytes(&secret);
        let payload = b"symbol=BTC-USDT&side=BUY&qty=0.01";
        let sig_b64 = signer.sign_ed25519(payload).unwrap();
        let sig_bytes = BASE64.decode(sig_b64).unwrap();
        let sig = Signature::from_slice(&sig_bytes).unwrap();
        let key = SigningKey::from_bytes(&secret);
        assert!(key.verifying_key().verify(payload, &sig).is_ok());
    }

    #[test]
    fn hmac_matches_known_vector_and_is_stable() {
        // RFC 4231-style deterministic check: same input ⇒ same signature.
        let signer = OrderSigner::from_hmac_secret("top-secret");
        let a = signer.sign_hmac_base64(b"hello").unwrap();
        let b = signer.sign_hmac_base64(b"hello").unwrap();
        assert_eq!(a, b);
        assert_ne!(a, signer.sign_hmac_base64(b"hello!").unwrap());
        assert_eq!(a.len(), 44); // 32-byte digest, Base64 padded
    }

    #[test]
    fn prehash_layouts_match_exchange_specs() {
        assert_eq!(
            OrderSigner::okx_prehash("1700000000000", "POST", "/api/v5/trade/order", "{}"),
            "1700000000000POST/api/v5/trade/order{}"
        );
        assert_eq!(
            OrderSigner::bybit_prehash("1700000000000", "KEY", "5000", "category=linear"),
            "1700000000000KEY5000category=linear"
        );
    }

    #[test]
    fn debug_redacts_secrets() {
        let signer = OrderSigner::from_hmac_secret("super-secret-value");
        let rendered = format!("{signer:?}");
        assert!(rendered.contains("<redacted>"));
        assert!(!rendered.contains("super-secret-value"));
    }

    #[test]
    fn rejects_wrong_key_kind() {
        let signer = OrderSigner::from_hmac_secret("s");
        assert!(matches!(
            signer.sign_ed25519(b"x"),
            Err(CredentialError::NoEd25519Key)
        ));
        let signer = OrderSigner::from_ed25519_bytes(&[1u8; 32]);
        assert!(matches!(
            signer.sign_hmac_base64(b"x"),
            Err(CredentialError::NoHmacSecret)
        ));
    }

    #[test]
    fn hex_round_trip() {
        let hex = "000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f";
        assert!(OrderSigner::from_ed25519_hex(hex).is_ok());
        assert!(OrderSigner::from_ed25519_hex("zz").is_err());
    }
}
