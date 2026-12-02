//! Client identity, nonces and envelope signing.
//!
//! The canonical bytes and verification live in `lq-gateway`; the client only
//! holds the private key and a strictly increasing nonce. Signing is done over
//! the same [`SignedCommand::signing_bytes`] the Gateway verifies, so a client
//! cannot drift from the edge protocol.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use ed25519_dalek::{Signer as _, SigningKey};
use lq_gateway::{AuthProof, GatewayCommand, SignedCommand};
use lq_sequencer::MarketId;

use crate::error::ClientError;

#[derive(Clone)]
pub struct ClientSigner {
    client_id: String,
    key: SigningKey,
    next_nonce: u64,
}

impl std::fmt::Debug for ClientSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ClientSigner")
            .field("client_id", &self.client_id)
            .field("public_key", &self.verifying_key_hex())
            .finish_non_exhaustive()
    }
}

impl ClientSigner {
    /// Deterministic paper identity from a 32-byte seed. Never use a literal
    /// seed for anything that is not paper trading.
    pub fn from_seed(client_id: impl Into<String>, seed: [u8; 32]) -> Self {
        Self {
            client_id: client_id.into(),
            key: SigningKey::from_bytes(&seed),
            next_nonce: 0,
        }
    }

    /// Load a 64-hex-character Ed25519 seed (an optional `0x` prefix is
    /// accepted). Secrets come from the environment or a secret manager, never
    /// from a checked-in file.
    pub fn from_secret_hex(client_id: impl Into<String>, hex: &str) -> Result<Self, ClientError> {
        let hex = hex.trim().trim_start_matches("0x");
        let bytes = decode_hex(hex).ok_or(ClientError::InvalidKeyHex)?;
        let seed: [u8; 32] = bytes
            .as_slice()
            .try_into()
            .map_err(|_| ClientError::InvalidKeyLength(bytes.len()))?;
        Ok(Self::from_seed(client_id, seed))
    }

    pub fn client_id(&self) -> &str {
        &self.client_id
    }

    pub fn public_key_hex(&self) -> String {
        self.verifying_key_hex()
    }

    pub fn verifying_key_hex(&self) -> String {
        self.key
            .verifying_key()
            .to_bytes()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect()
    }

    /// Next strictly increasing nonce.
    pub fn next_nonce(&mut self) -> u64 {
        self.next_nonce = self.next_nonce.saturating_add(1);
        self.next_nonce
    }

    pub fn last_nonce(&self) -> u64 {
        self.next_nonce
    }

    /// Never move the counter backwards after a duplicate/replay response.
    pub fn observe_used_nonce(&mut self, nonce: u64) {
        if nonce > self.next_nonce {
            self.next_nonce = nonce;
        }
    }

    pub fn sign(
        &self,
        market: MarketId,
        nonce: u64,
        ts_ms: u64,
        command: GatewayCommand,
    ) -> SignedCommand {
        let mut envelope = SignedCommand {
            market,
            auth: AuthProof {
                client_id: self.client_id.clone(),
                nonce,
                ts_ms,
                signature: String::new(),
            },
            command,
        };
        let signature = self.key.sign(&envelope.signing_bytes());
        envelope.auth.signature = BASE64.encode(signature.to_bytes());
        envelope
    }
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() / 2);
    for i in (0..bytes.len()).step_by(2) {
        let hi = (bytes[i] as char).to_digit(16)?;
        let lo = (bytes[i + 1] as char).to_digit(16)?;
        out.push((hi * 16 + lo) as u8);
    }
    Some(out)
}
