//! Latency sample collection, percentile statistics, baseline delta calculation,
//! and the `>5.0%` performance regression gate.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::Duration;

/// Maximum permitted latency increase or throughput drop before flagging a regression.
pub const REGRESSION_THRESHOLD_PCT: f64 = 5.0;

/// Regression gate outcome for a single benchmark scenario.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GateStatus {
    /// Within the permitted ±5.0% variance band relative to baseline.
    Pass,
    /// Measurably faster than baseline beyond the threshold.
    Improved,
    /// Exceeded `> +5.0%` latency increase or `< -5.0%` throughput decrease.
    Regression,
    /// No prior baseline entry existed for this scenario.
    NewBaseline,
}

impl GateStatus {
    /// Returns a compact badge string suitable for terminal and Markdown tables.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Improved => "IMPROVED",
            Self::Regression => "REGRESSION",
            Self::NewBaseline => "NEW BASELINE",
        }
    }
}

impl fmt::Display for GateStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Aggregated latency and throughput metrics for one benchmark scenario.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MetricSummary {
    /// Number of timed samples collected.
    pub sample_count: usize,
    /// Total logical operations executed across all timed samples.
    pub total_ops: u64,
    /// Total elapsed time across all timed samples in microseconds.
    pub total_duration_us: f64,
    /// Throughput in logical operations per second.
    pub ops_per_sec: f64,
    /// Arithmetic mean sample latency in microseconds.
    pub mean_us: f64,
    /// Minimum sample latency in microseconds.
    pub min_us: f64,
    /// Median (50th percentile) sample latency in microseconds.
    pub p50_us: f64,
    /// 95th percentile sample latency in microseconds.
    pub p95_us: f64,
    /// 99th percentile sample latency in microseconds.
    pub p99_us: f64,
    /// Maximum sample latency in microseconds.
    pub max_us: f64,
}

impl MetricSummary {
    /// Constructs a zeroed summary when no samples were recorded.
    pub const fn empty() -> Self {
        Self {
            sample_count: 0,
            total_ops: 0,
            total_duration_us: 0.0,
            ops_per_sec: 0.0,
            mean_us: 0.0,
            min_us: 0.0,
            p50_us: 0.0,
            p95_us: 0.0,
            p99_us: 0.0,
            max_us: 0.0,
        }
    }
}

/// Percentage delta comparing a current run against a prior baseline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeltaComparison {
    /// Previous baseline median latency in microseconds.
    pub baseline_p50_us: f64,
    /// Previous baseline throughput in ops/sec.
    pub baseline_ops_per_sec: f64,
    /// Latency delta in percent (`> 0.0` means slower, `< 0.0` means faster).
    pub latency_delta_pct: f64,
    /// Throughput delta in percent (`< 0.0` means slower, `> 0.0` means faster).
    pub throughput_delta_pct: f64,
    /// Evaluated regression gate status.
    pub status: GateStatus,
}

/// Accumulates timed latency samples and computes percentile / throughput summaries.
#[derive(Debug, Clone, Default)]
pub struct LatencyCollector {
    samples_us: Vec<f64>,
    total_ops: u64,
}

impl LatencyCollector {
    /// Creates an empty latency collector.
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a latency collector pre-allocated for `capacity` samples.
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            samples_us: Vec::with_capacity(capacity),
            total_ops: 0,
        }
    }

    /// Records one timed `Duration` covering `ops` logical operations.
    pub fn record_duration(&mut self, duration: Duration, ops: u64) {
        self.record_us(duration.as_secs_f64() * 1_000_000.0, ops);
    }

    /// Records one latency sample in microseconds covering `ops` logical operations.
    pub fn record_us(&mut self, duration_us: f64, ops: u64) {
        let clamped = if duration_us.is_finite() && duration_us >= 0.0 {
            duration_us
        } else {
            0.0
        };
        self.samples_us.push(clamped);
        self.total_ops = self.total_ops.saturating_add(ops);
    }

    /// Returns the number of samples collected so far.
    pub fn len(&self) -> usize {
        self.samples_us.len()
    }

    /// Returns `true` if no samples have been recorded.
    pub fn is_empty(&self) -> bool {
        self.samples_us.is_empty()
    }

    /// Computes summary statistics (ops/sec, mean, min, p50, p95, p99, max).
    pub fn finish(&self) -> MetricSummary {
        if self.samples_us.is_empty() {
            return MetricSummary::empty();
        }

        let mut sorted = self.samples_us.clone();
        sorted.sort_by(f64::total_cmp);

        let sample_count = sorted.len();
        let total_duration_us: f64 = sorted.iter().copied().sum();
        let mean_us = total_duration_us / (sample_count as f64);
        let ops_per_sec = if total_duration_us > 0.0 {
            (self.total_ops as f64) / (total_duration_us / 1_000_000.0)
        } else {
            0.0
        };

        let min_us = sorted.first().copied().unwrap_or(0.0);
        let max_us = sorted.last().copied().unwrap_or(0.0);

        MetricSummary {
            sample_count,
            total_ops: self.total_ops,
            total_duration_us,
            ops_per_sec,
            mean_us,
            min_us,
            p50_us: percentile_sorted(&sorted, 50.0),
            p95_us: percentile_sorted(&sorted, 95.0),
            p99_us: percentile_sorted(&sorted, 99.0),
            max_us,
        }
    }
}

/// Computes the `p`-th percentile (`0.0..=100.0`) on an already-sorted non-empty slice
/// using linear interpolation (R-7 method).
pub fn percentile_sorted(sorted: &[f64], p: f64) -> f64 {
    let n = sorted.len();
    if n == 0 {
        return 0.0;
    }
    if n == 1 {
        return sorted[0];
    }

    let clamped_p = p.clamp(0.0, 100.0);
    let rank = (clamped_p / 100.0) * ((n - 1) as f64);
    let lo = (rank.floor() as usize).min(n - 1);
    let hi = (rank.ceil() as usize).min(n - 1);
    let frac = rank - (lo as f64);

    let lo_val = sorted.get(lo).copied().unwrap_or(0.0);
    let hi_val = sorted.get(hi).copied().unwrap_or(lo_val);
    lo_val + frac * (hi_val - lo_val)
}

/// Computes `((current - baseline) / baseline) * 100.0`, returning `0.0` if `baseline <= 0.0`.
pub fn pct_delta(current: f64, baseline: f64) -> f64 {
    if baseline <= 0.0 || !baseline.is_finite() || !current.is_finite() {
        return 0.0;
    }
    ((current - baseline) / baseline) * 100.0
}

/// Evaluates `current` against an optional `baseline` using the default `5.0%` regression gate.
pub fn compare_against_baseline(
    current: &MetricSummary,
    baseline: Option<&MetricSummary>,
) -> (GateStatus, Option<DeltaComparison>) {
    compare_with_threshold(current, baseline, REGRESSION_THRESHOLD_PCT)
}

/// Evaluates `current` against an optional `baseline` using a configurable threshold percentage.
pub fn compare_with_threshold(
    current: &MetricSummary,
    baseline: Option<&MetricSummary>,
    threshold_pct: f64,
) -> (GateStatus, Option<DeltaComparison>) {
    let Some(base) = baseline else {
        return (GateStatus::NewBaseline, None);
    };

    let base_lat = if base.p50_us > 0.0 {
        base.p50_us
    } else {
        base.mean_us
    };
    let cur_lat = if current.p50_us > 0.0 {
        current.p50_us
    } else {
        current.mean_us
    };

    let latency_delta_pct = pct_delta(cur_lat, base_lat);
    let throughput_delta_pct = pct_delta(current.ops_per_sec, base.ops_per_sec);

    let status = if latency_delta_pct > threshold_pct || throughput_delta_pct < -threshold_pct {
        GateStatus::Regression
    } else if latency_delta_pct < -threshold_pct || throughput_delta_pct > threshold_pct {
        GateStatus::Improved
    } else {
        GateStatus::Pass
    };

    let delta = DeltaComparison {
        baseline_p50_us: base.p50_us,
        baseline_ops_per_sec: base.ops_per_sec,
        latency_delta_pct,
        throughput_delta_pct,
        status,
    };

    (status, Some(delta))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn approx_eq(a: f64, b: f64, eps: f64) -> bool {
        (a - b).abs() <= eps
    }

    #[test]
    fn collector_computes_percentiles_and_ops_per_sec() {
        let mut collector = LatencyCollector::with_capacity(100);
        // Push 1.0..=100.0 microseconds in reverse order to verify sorting.
        for i in (1..=100).rev() {
            collector.record_us(i as f64, 1);
        }
        let summary = collector.finish();

        assert_eq!(summary.sample_count, 100);
        assert_eq!(summary.total_ops, 100);
        assert!(approx_eq(summary.total_duration_us, 5_050.0, 1e-6));
        assert!(approx_eq(summary.mean_us, 50.5, 1e-6));
        assert!(approx_eq(summary.min_us, 1.0, 1e-6));
        assert!(approx_eq(summary.max_us, 100.0, 1e-6));
        assert!(approx_eq(summary.p50_us, 50.5, 1e-6));
        assert!(approx_eq(summary.p95_us, 95.05, 1e-6));
        assert!(approx_eq(summary.p99_us, 99.01, 1e-6));
        // 100 ops in 5050 us = 100 / 0.00505 = 19801.980198... ops/s
        assert!(approx_eq(summary.ops_per_sec, 100.0 / 0.005_05, 1e-3));
    }

    #[test]
    fn empty_and_single_sample_edge_cases() {
        let empty = LatencyCollector::new().finish();
        assert_eq!(empty.sample_count, 0);
        assert_eq!(empty.ops_per_sec, 0.0);
        assert_eq!(empty.p50_us, 0.0);

        let mut single = LatencyCollector::new();
        single.record_duration(Duration::from_micros(250), 10);
        let summary = single.finish();
        assert_eq!(summary.sample_count, 1);
        assert_eq!(summary.total_ops, 10);
        assert!(approx_eq(summary.p50_us, 250.0, 1e-6));
        assert!(approx_eq(summary.p95_us, 250.0, 1e-6));
        assert!(approx_eq(summary.p99_us, 250.0, 1e-6));
        assert!(approx_eq(summary.ops_per_sec, 40_000.0, 1e-3));
    }

    #[test]
    fn regression_gate_triggers_above_five_percent() {
        let base = MetricSummary {
            sample_count: 100,
            total_ops: 100,
            total_duration_us: 10_000.0,
            ops_per_sec: 10_000.0,
            mean_us: 100.0,
            min_us: 90.0,
            p50_us: 100.0,
            p95_us: 110.0,
            p99_us: 120.0,
            max_us: 130.0,
        };

        // No baseline -> NewBaseline
        let (status, delta) = compare_against_baseline(&base, None);
        assert_eq!(status, GateStatus::NewBaseline);
        assert!(delta.is_none());

        // Exactly +5.0% latency and -5.0% throughput -> still Pass (gate is strictly > 5.0%)
        let boundary = MetricSummary {
            p50_us: 105.0,
            ops_per_sec: 9_500.0,
            ..base.clone()
        };
        let (status, delta) = compare_against_baseline(&boundary, Some(&base));
        assert_eq!(status, GateStatus::Pass);
        assert!(delta.is_some());

        // +5.1% latency increase -> Regression
        let slower_latency = MetricSummary {
            p50_us: 105.1,
            ops_per_sec: 9_900.0,
            ..base.clone()
        };
        let (status, delta) = compare_against_baseline(&slower_latency, Some(&base));
        assert_eq!(status, GateStatus::Regression);
        if let Some(d) = delta {
            assert!(approx_eq(d.latency_delta_pct, 5.1, 1e-6));
        }

        // -5.1% throughput drop (even with flat p50) -> Regression
        let slower_throughput = MetricSummary {
            p50_us: 100.0,
            ops_per_sec: 9_490.0,
            ..base.clone()
        };
        let (status, delta) = compare_against_baseline(&slower_throughput, Some(&base));
        assert_eq!(status, GateStatus::Regression);
        if let Some(d) = delta {
            assert!(approx_eq(d.throughput_delta_pct, -5.1, 1e-6));
        }

        // -10% latency and +12% throughput -> Improved
        let faster = MetricSummary {
            p50_us: 90.0,
            ops_per_sec: 11_200.0,
            ..base.clone()
        };
        let (status, delta) = compare_against_baseline(&faster, Some(&base));
        assert_eq!(status, GateStatus::Improved);
        if let Some(d) = delta {
            assert!(approx_eq(d.latency_delta_pct, -10.0, 1e-6));
            assert!(approx_eq(d.throughput_delta_pct, 12.0, 1e-6));
        }
    }
}
