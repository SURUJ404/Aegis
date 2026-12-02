//! `lq-gateway`: cryptographic order signing **and** the signed-order edge.
//!
//! Two related responsibilities:
//!
//! - [`signer`] loads venue signing material (Ed25519/HMAC) for CEX adapters.
//!   Secrets are zeroized on drop and redacted from `Debug`.
//! - [`order`] and [`gateway`] implement the client-facing order ingress:
//!   Ed25519-signed commands, canonical payloads, timestamp windows, per-client
//!   rate limits, replay protection, schema validation and sequencer handoff.
//!
//! The state machine (`lq-perps`) remains the authority on margin and risk;
//! the gateway only guarantees that what enters the ordered log is
//! authenticated, well-formed and fresh.

pub mod gateway;
pub mod limits;
pub mod order;
pub mod server;
pub mod signer;

pub use gateway::{
    AdmittedCommand, CommandSink, GatewayConfig, GatewayError, GatewayReceipt, GatewayStats,
    KeyRegistry, OrderGateway,
};
pub use limits::{NonceTracker, RateLimitConfig, RateLimiter};
pub use order::{
    verifying_key_from_base64, verifying_key_from_hex, AuthProof, GatewayCommand, SignatureError,
    SignedCommand,
};
pub use server::{
    build_router, build_router_with_sink, GatewayServer, StatusResponse, SubmitResponse,
};
pub use signer::{CredentialError, OrderSigner};

/// Environment variable carrying the shared HMAC secret.
pub const ENV_HMAC_SECRET: &str = "AEGIS_CEX_SECRET_KEY";
/// Environment variable carrying a hex-encoded Ed25519 signing key.
pub const ENV_ED25519_KEY: &str = "AEGIS_CEX_ED25519_KEY";
