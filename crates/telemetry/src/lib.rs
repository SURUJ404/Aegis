//! Observability infrastructure.
//!
//! `lq-telemetry` provides:
//! - [`logging::init_logging`] — global `tracing` setup (plain or JSON).
//! - [`metrics::Metrics`] — Prometheus registry wired to market / execution /
//!   latency / engine-state signals.
//! - [`metrics::MetricsServer`] — an axum endpoint exposing `/metrics` and
//!   `/healthz`.

pub mod latency;
pub mod logging;
pub mod metrics;

pub use latency::EngineLatencyTracker;
pub use logging::init_logging;
pub use lq_core::state::LatencySnapshot;
pub use metrics::{Metrics, MetricsServer, TelemetryError};
