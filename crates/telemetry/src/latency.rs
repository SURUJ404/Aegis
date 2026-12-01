//! Hot-path engine latency telemetry.
//!
//! [`EngineLatencyTracker`] records per-operation nanosecond timings into a
//! fixed-memory [`hdrhistogram::Histogram`]. Recording is allocation-free, so it
//! can sit directly on the matching/execution path. The tracker periodically
//! folds the histogram into a [`LatencySnapshot`] (p50 / p99 / p99.9 / max)
//! which the API server and WebSocket stream publish to the dashboard.

use hdrhistogram::Histogram;
use std::time::Instant;

pub use lq_core::state::LatencySnapshot;

/// Single-threaded, zero-allocation latency tracker for the matching engine hot
/// path.
pub struct EngineLatencyTracker {
    hist: Histogram<u64>,
    last_emit: Instant,
}

impl EngineLatencyTracker {
    pub fn new() -> Self {
        // Tracks 1ns to 10 seconds with 3 significant digits of precision
        // (~40KB fixed memory). Created once at startup; never reallocates.
        let hist = Histogram::<u64>::new_with_bounds(1, 10_000_000_000, 3)
            .expect("valid histogram bounds");
        Self {
            hist,
            last_emit: Instant::now(),
        }
    }

    /// Record one operation's elapsed time. Saturates at the histogram bounds
    /// instead of panicking if an OS stall exceeds ten seconds.
    #[inline(always)]
    pub fn record_ns(&mut self, elapsed_ns: u64) {
        let _ = self.hist.record(elapsed_ns.clamp(1, 10_000_000_000));
    }

    /// Fold the histogram into a snapshot once `interval_ms` has elapsed.
    /// Returns `None` until the interval passes. Resets the histogram so each
    /// snapshot reports only the window it covers.
    pub fn maybe_snapshot(&mut self, interval_ms: u64) -> Option<LatencySnapshot> {
        if self.last_emit.elapsed().as_millis() < interval_ms as u128 {
            return None;
        }
        let snap = self.snapshot();
        self.hist.reset();
        Some(snap)
    }

    /// Unconditional snapshot of the current histogram window.
    pub fn snapshot(&mut self) -> LatencySnapshot {
        self.last_emit = Instant::now();
        LatencySnapshot {
            p50_ns: self.hist.value_at_quantile(0.50),
            p99_ns: self.hist.value_at_quantile(0.99),
            p999_ns: self.hist.value_at_quantile(0.999),
            max_ns: self.hist.max(),
            sample_count: self.hist.len(),
        }
    }

    /// Total samples recorded since the last reset.
    pub fn sample_count(&self) -> u64 {
        self.hist.len()
    }
}

impl Default for EngineLatencyTracker {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_reports_recorded_quantiles() {
        let mut t = EngineLatencyTracker::new();
        for ns in 1..=1_000u64 {
            t.record_ns(ns);
        }
        let snap = t.snapshot();
        assert_eq!(snap.sample_count, 1_000);
        assert!(snap.p50_ns > 0 && snap.p50_ns <= snap.p99_ns);
        assert!(snap.p99_ns <= snap.p999_ns);
        assert!(snap.p999_ns <= snap.max_ns);
    }

    #[test]
    fn maybe_snapshot_respects_interval_and_resets() {
        let mut t = EngineLatencyTracker::new();
        t.record_ns(500);
        assert!(t.maybe_snapshot(60_000).is_none());
        let snap = t.maybe_snapshot(0).expect("interval elapsed");
        assert_eq!(snap.sample_count, 1);
        // Histogram was reset, so the next snapshot has no samples.
        let next = t.maybe_snapshot(0).expect("interval elapsed");
        assert_eq!(next.sample_count, 0);
    }

    #[test]
    fn record_ns_saturates_without_panicking() {
        let mut t = EngineLatencyTracker::new();
        t.record_ns(0);
        t.record_ns(u64::MAX);
        assert_eq!(t.sample_count(), 2);
    }
}
