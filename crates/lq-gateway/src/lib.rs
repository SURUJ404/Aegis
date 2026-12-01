//! Cryptographic order-signing gateway.
//!
//! This crate is deliberately small: it holds signing material behind
//! [`zeroize::ZeroizeOnDrop`] and exposes the two authentication schemes the
//! supported live venues use:
//!
//! - **Ed25519** request signatures (Binance / Bybit API-key style).
//! - **HMAC-SHA256 → Base64** prehash signatures (OKX V5 and the Bybit V5
//!   REST/WebSocket login flow).
//!
//! Keys are loaded **only** from the process environment. No key is ever
//! serialized, logged, or included in a `Debug` rendering: the `Debug` impls in
//! this crate print `<redacted>` in place of every secret.

pub mod signer;

pub use signer::{CredentialError, OrderSigner};

/// Environment variable carrying the shared HMAC secret.
pub const ENV_HMAC_SECRET: &str = "AEGIS_CEX_SECRET_KEY";
/// Environment variable carrying a hex-encoded Ed25519 signing key.
pub const ENV_ED25519_KEY: &str = "AEGIS_CEX_ED25519_KEY";
