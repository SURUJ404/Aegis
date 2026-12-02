//! Authenticated HTTP client for the signed-order Gateway.
//!
//! Every attempt signs a fresh envelope with the current clock timestamp and a
//! new nonce. The client distinguishes four operator-relevant outcomes:
//!
//! | Outcome | Meaning | Default action |
//! |---|---|---|
//! | `Accepted` | committed by the Gateway | continue |
//! | `Duplicate` | nonce already consumed (`409`) | treat as idempotent, never replay the order |
//! | `Stale` | timestamp outside the window | re-sign with a fresh clock and retry |
//! | `Rejected` | schema/auth failure | do not retry, surface to the strategy |
//! | `Retryable` | transport/rate/server failure | backoff and retry, bounded |
//!
//! Stale and rate-limit responses are retried internally with a *new* nonce and
//! timestamp. Transport failures are retried too; the caller must treat a
//! `Retryable` after exhaustion as an unknown outcome.

use std::sync::Arc;
use std::time::Duration;

use lq_gateway::{GatewayCommand, SignedCommand, SubmitResponse};
use lq_sequencer::MarketId;
use serde_json::Value;

use crate::clock::Clock;
use crate::error::ClientError;
use crate::signer::ClientSigner;

#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub base_url: String,
    /// Ingress path (`/v1/orders`, `/v1/commands`, …).
    pub path: String,
    pub max_attempts: u32,
    pub retry_backoff_ms: u64,
    pub request_timeout_ms: u64,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:8080".into(),
            path: "/v1/orders".into(),
            max_attempts: 3,
            retry_backoff_ms: 25,
            request_timeout_ms: 2_000,
        }
    }
}

impl ClientConfig {
    pub fn for_base_url(base_url: impl Into<String>) -> Self {
        Self {
            base_url: base_url.into(),
            ..Self::default()
        }
    }
}

/// Result of one logical client command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubmitOutcome {
    Accepted {
        global_seq: u64,
        attempts: u32,
    },
    /// The Gateway had already consumed this nonce. The command is not applied
    /// twice; the client should reconcile rather than replay it.
    Duplicate {
        attempts: u32,
    },
    /// The signed timestamp was outside the Gateway window.
    Stale {
        code: String,
        attempts: u32,
    },
    /// The Gateway rejected the command (auth/schema/other) and retrying the
    /// same command will not help.
    Rejected {
        code: String,
        status: u16,
        attempts: u32,
    },
    /// Transport, rate-limit or server failure after the retry budget.
    Retryable {
        error: String,
        attempts: u32,
    },
}

impl SubmitOutcome {
    pub fn is_accepted(&self) -> bool {
        matches!(self, Self::Accepted { .. })
    }

    pub fn code(&self) -> Option<&str> {
        match self {
            Self::Stale { code, .. } | Self::Rejected { code, .. } => Some(code),
            Self::Retryable { .. } => Some("retryable"),
            Self::Duplicate { .. } => Some("nonce_replay"),
            Self::Accepted { .. } => None,
        }
    }
}

pub struct GatewayClient {
    http: reqwest::Client,
    cfg: ClientConfig,
    signer: ClientSigner,
    clock: Arc<dyn Clock>,
}

impl std::fmt::Debug for GatewayClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GatewayClient")
            .field("url", &self.url())
            .field("signer", &self.signer)
            .finish_non_exhaustive()
    }
}

impl GatewayClient {
    pub fn new(
        cfg: ClientConfig,
        signer: ClientSigner,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, ClientError> {
        if !cfg.base_url.starts_with("http://") && !cfg.base_url.starts_with("https://") {
            return Err(ClientError::InvalidUrl(cfg.base_url));
        }
        let http = reqwest::Client::builder()
            .timeout(Duration::from_millis(cfg.request_timeout_ms.max(1)))
            .build()
            .map_err(|e| ClientError::Http(e.to_string()))?;
        Ok(Self {
            http,
            cfg,
            signer,
            clock,
        })
    }

    pub fn url(&self) -> String {
        format!(
            "{}{}",
            self.cfg.base_url.trim_end_matches('/'),
            self.cfg.path
        )
    }

    pub fn client_id(&self) -> &str {
        self.signer.client_id()
    }

    pub fn public_key_hex(&self) -> String {
        self.signer.public_key_hex()
    }

    pub fn signer(&self) -> &ClientSigner {
        &self.signer
    }

    pub fn signer_mut(&mut self) -> &mut ClientSigner {
        &mut self.signer
    }

    pub fn clock(&self) -> Arc<dyn Clock> {
        Arc::clone(&self.clock)
    }

    /// Send exactly one already-signed envelope, with no retries. Useful for
    /// duplicate/replay exercises and for callers that own their own retry
    /// policy.
    pub async fn submit_envelope(&self, envelope: &SignedCommand) -> SubmitOutcome {
        match self.send_once(envelope).await {
            Ok(ResponseResult::Accepted { global_seq }) => SubmitOutcome::Accepted {
                global_seq,
                attempts: 1,
            },
            Ok(ResponseResult::Rejected { code, status }) => SubmitOutcome::Rejected {
                code,
                status,
                attempts: 1,
            },
            Ok(ResponseResult::Stale { code }) => SubmitOutcome::Stale { code, attempts: 1 },
            Ok(ResponseResult::Duplicate) => SubmitOutcome::Duplicate { attempts: 1 },
            Ok(ResponseResult::Retryable { error }) => {
                SubmitOutcome::Retryable { error, attempts: 1 }
            }
            Err(error) => SubmitOutcome::Retryable { error, attempts: 1 },
        }
    }

    /// Sign and submit one command with bounded retries for transient
    /// conditions. Stale timestamps are re-signed with a fresh clock.
    pub async fn submit_command(
        &mut self,
        market: MarketId,
        command: GatewayCommand,
    ) -> SubmitOutcome {
        let max = self.cfg.max_attempts.max(1);
        let mut last_error = String::from("no attempt made");

        for attempt in 1..=max {
            let ts_ms = self.clock.now_ms();
            let nonce = self.signer.next_nonce();
            let envelope = self
                .signer
                .sign(market.clone(), nonce, ts_ms, command.clone());
            match self.send_once(&envelope).await {
                Ok(ResponseResult::Accepted { global_seq }) => {
                    return SubmitOutcome::Accepted {
                        global_seq,
                        attempts: attempt,
                    }
                }
                Ok(ResponseResult::Duplicate) => {
                    // The nonce is already consumed; do not replay the command.
                    return SubmitOutcome::Duplicate { attempts: attempt };
                }
                Ok(ResponseResult::Stale { code }) => {
                    last_error = code.clone();
                    if attempt < max {
                        self.backoff(attempt).await;
                        continue;
                    }
                    return SubmitOutcome::Stale {
                        code,
                        attempts: attempt,
                    };
                }
                Ok(ResponseResult::Rejected { code, status }) => {
                    return SubmitOutcome::Rejected {
                        code,
                        status,
                        attempts: attempt,
                    }
                }
                Ok(ResponseResult::Retryable { error }) | Err(error) => {
                    last_error = error;
                    if attempt < max {
                        self.backoff(attempt).await;
                        continue;
                    }
                }
            }
        }

        SubmitOutcome::Retryable {
            error: last_error,
            attempts: max,
        }
    }

    pub async fn place(
        &mut self,
        market: MarketId,
        order: lq_sequencer::PlaceOrderCmd,
    ) -> SubmitOutcome {
        self.submit_command(market, GatewayCommand::Place { order })
            .await
    }

    pub async fn cancel(&mut self, market: MarketId, order_id: uuid::Uuid) -> SubmitOutcome {
        self.submit_command(market, GatewayCommand::Cancel { order_id })
            .await
    }

    pub async fn replace(
        &mut self,
        market: MarketId,
        old_order_id: uuid::Uuid,
        new: lq_sequencer::PlaceOrderCmd,
    ) -> SubmitOutcome {
        self.submit_command(
            market,
            GatewayCommand::Replace {
                old_order_id,
                new: Box::new(new),
            },
        )
        .await
    }

    async fn backoff(&self, attempt: u32) {
        let factor = u64::from(attempt.max(1));
        let delay = self.cfg.retry_backoff_ms.saturating_mul(factor);
        if delay > 0 {
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
    }

    async fn send_once(&self, envelope: &SignedCommand) -> Result<ResponseResult, String> {
        let response = self
            .http
            .post(self.url())
            .json(envelope)
            .send()
            .await
            .map_err(|e| e.to_string())?;

        let status = response.status();
        let body = response.text().await.map_err(|e| e.to_string())?;
        let parsed: Value = serde_json::from_str(&body).unwrap_or(Value::Null);
        let code = parsed
            .get("code")
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_owned();

        if status.is_success() {
            let submit: SubmitResponse =
                serde_json::from_value(parsed).map_err(|e| format!("bad success body: {e}"))?;
            if submit.accepted {
                return Ok(ResponseResult::Accepted {
                    global_seq: submit.global_seq.unwrap_or(0),
                });
            }
            return Ok(ResponseResult::Rejected {
                code: submit.code.unwrap_or_else(|| "rejected".into()),
                status: status.as_u16(),
            });
        }

        match status.as_u16() {
            409 => Ok(ResponseResult::Duplicate),
            400 if code == "timestamp_stale" || code == "timestamp_in_future" => {
                Ok(ResponseResult::Stale { code })
            }
            400 | 401 | 403 | 404 | 422 => Ok(ResponseResult::Rejected {
                code,
                status: status.as_u16(),
            }),
            _ => Ok(ResponseResult::Retryable {
                error: format!("HTTP {} {}", status.as_u16(), code),
            }),
        }
    }
}

enum ResponseResult {
    Accepted { global_seq: u64 },
    Rejected { code: String, status: u16 },
    Stale { code: String },
    Duplicate,
    Retryable { error: String },
}
