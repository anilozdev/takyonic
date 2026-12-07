//! Nanosecond latency recording and deterministic percentile computation.

use std::time::Duration;

/// Recorded latencies plus the wall-clock span of a benchmark case.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LatencyStats {
    samples: Vec<u64>,
    elapsed: Duration,
}

impl LatencyStats {
    /// Creates an empty recorder.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records one duration in nanoseconds, guarding against optimisation.
    pub fn record_ns(&mut self, nanoseconds: u64) {
        self.samples.push(std::hint::black_box(nanoseconds));
    }

    /// Records one [`Duration`].
    pub fn record_duration(&mut self, duration: Duration) {
        self.record_ns(duration.as_nanos() as u64);
    }

    /// Overrides the elapsed wall-clock span used for throughput.
    pub fn set_elapsed(&mut self, elapsed: Duration) {
        self.elapsed = elapsed;
    }

    /// Builder-style elapsed-time override.
    #[must_use]
    pub fn with_elapsed(mut self, elapsed: Duration) -> Self {
        self.set_elapsed(elapsed);
        self
    }

    /// Elapsed wall-clock span of the case.
    #[must_use]
    pub const fn elapsed(&self) -> Duration {
        self.elapsed
    }

    /// Number of recorded samples.
    #[must_use]
    pub fn len(&self) -> usize {
        self.samples.len()
    }

    /// Returns `true` when no samples were recorded.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Raw sample values in arrival order.
    #[must_use]
    pub fn samples(&self) -> &[u64] {
        &self.samples
    }

    /// Fastest recorded latency (zero when empty).
    #[must_use]
    pub fn min_ns(&self) -> u64 {
        self.samples.iter().copied().min().unwrap_or(0)
    }

    /// Slowest recorded latency (zero when empty).
    #[must_use]
    pub fn max_ns(&self) -> u64 {
        self.samples.iter().copied().max().unwrap_or(0)
    }

    /// Arithmetic mean latency in nanoseconds (zero when empty).
    #[must_use]
    pub fn mean_ns(&self) -> f64 {
        if self.samples.is_empty() {
            0.0
        } else {
            self.samples
                .iter()
                .map(|value| u128::from(*value))
                .sum::<u128>() as f64
                / self.samples.len() as f64
        }
    }

    /// Nearest-rank percentile in nanoseconds; `percentile` is in `[0, 1]`.
    #[must_use]
    pub fn percentile_ns(&self, percentile: f64) -> u64 {
        if self.samples.is_empty() {
            return 0;
        }
        let clamped = percentile.clamp(0.0, 1.0);
        let mut sorted = self.samples.clone();
        sorted.sort_unstable();
        let rank = (clamped * sorted.len() as f64).ceil() as usize;
        let index = rank.saturating_sub(1).min(sorted.len() - 1);
        sorted[index]
    }

    /// 50th percentile in nanoseconds.
    #[must_use]
    pub fn p50_ns(&self) -> u64 {
        self.percentile_ns(0.50)
    }

    /// 95th percentile in nanoseconds.
    #[must_use]
    pub fn p95_ns(&self) -> u64 {
        self.percentile_ns(0.95)
    }

    /// 99th percentile in nanoseconds.
    #[must_use]
    pub fn p99_ns(&self) -> u64 {
        self.percentile_ns(0.99)
    }

    /// 99.9th percentile in nanoseconds.
    #[must_use]
    pub fn p999_ns(&self) -> u64 {
        self.percentile_ns(0.999)
    }

    /// Operations per second over the recorded wall-clock span.
    #[must_use]
    pub fn throughput_per_sec(&self) -> f64 {
        let seconds = self.elapsed().as_secs_f64();
        if seconds <= 0.0 {
            0.0
        } else {
            self.len() as f64 / seconds
        }
    }

    /// Merges another recorder, keeping the longest elapsed span.
    pub fn merge(&mut self, other: &Self) {
        self.samples.extend_from_slice(&other.samples);
        self.elapsed = self.elapsed.max(other.elapsed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_match_known_distribution() {
        let mut stats = LatencyStats::new();
        for value in (1..=100_u64).rev() {
            stats.record_ns(value);
        }
        assert_eq!(stats.len(), 100);
        assert_eq!(stats.min_ns(), 1);
        assert_eq!(stats.max_ns(), 100);
        assert!((stats.mean_ns() - 50.5).abs() < f64::EPSILON);
        assert_eq!(stats.p50_ns(), 50);
        assert_eq!(stats.p95_ns(), 95);
        assert_eq!(stats.p99_ns(), 99);
        assert_eq!(stats.p999_ns(), 100);
    }

    #[test]
    fn throughput_and_merge_are_deterministic() {
        let mut stats = LatencyStats::new();
        for _ in 0..60 {
            stats.record_ns(7);
        }
        stats.set_elapsed(Duration::from_secs(2));
        assert_eq!(stats.p95_ns(), 7);
        assert!((stats.throughput_per_sec() - 30.0).abs() < f64::EPSILON);

        let mut other = LatencyStats::new();
        for _ in 0..40 {
            other.record_ns(9);
        }
        other.set_elapsed(Duration::from_secs(1));
        stats.merge(&other);
        assert_eq!(stats.len(), 100);
        assert_eq!(stats.p50_ns(), 7);
        assert_eq!(stats.p99_ns(), 9);
        assert!((stats.throughput_per_sec() - 50.0).abs() < f64::EPSILON);
    }
}
