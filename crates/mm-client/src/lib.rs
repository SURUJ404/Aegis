//! External paper market-making client for Aegis.
//!
//! The client is deliberately **outside** the money state machine:
//!
//! ```text
//! MarketState ──► QuotePlanner (lq-strategy) ──► signed command
//!                                                │
//!                                      GatewayClient (Ed25519)
//!                                                │
//!                                     POST /v1/orders (Gateway)
//!                                                │
//!                                    Sequencer<PerpsState> (paper)
//! ```
//!
//! It contains no venue adapter and cannot place live/on-chain orders. The
//! strategy may run in-process here as a paper demo; that is the only place a
//! strategy is allowed to live in Stage 8.
//!
//! Key properties:
//!
//! - deterministic order ids from a session seed, so replay/backtest parity is
//!   testable;
//! - one new nonce and a fresh signed timestamp per attempt;
//! - stale timestamps re-sign and retry, rate limits/transient failures retry
//!   with bounded backoff, duplicate nonces are treated as idempotent and never
//!   replayed;
//! - every money value crossing the wire is `Decimal`; no floats are signed.

pub mod client;
pub mod clock;
pub mod error;
pub mod planner;
pub mod runner;
pub mod signer;

pub use client::{ClientConfig, GatewayClient, SubmitOutcome};
pub use clock::{Clock, FixedClock, SystemClock};
pub use error::ClientError;
pub use planner::{DeterministicIds, PlannedAction, QuotePlanner};
pub use runner::{MmRunner, RunnerStats, TickReport};
pub use signer::ClientSigner;
