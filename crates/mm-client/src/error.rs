//! Client errors that happen before a command reaches the Gateway.

use thiserror::Error;

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("signing key must be 32 bytes of hex (got {0} bytes)")]
    InvalidKeyLength(usize),
    #[error("signing key is not valid hex")]
    InvalidKeyHex,
    #[error("invalid gateway base url: {0}")]
    InvalidUrl(String),
    #[error("http client: {0}")]
    Http(String),
    #[error("response body: {0}")]
    Body(String),
}
