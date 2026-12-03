use std::fmt;
use std::time::Duration;

use crate::render::format_duration;

/// Order statistics of one set of latency samples.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Summary {
    pub count: usize,
    pub min: Duration,
    pub mean: Duration,
    pub p50: Duration,
    pub p90: Duration,
    pub p99: Duration,
    pub p999: Duration,
    pub max: Duration,
}

impl Summary {
    /// Returns `None` for an empty sample set, because no percentile exists.
    pub fn from_samples(samples: &[Duration]) -> Option<Self> {
        Self::from_sorted(&sorted(samples))
    }

    /// Same as [`Summary::from_samples`] for samples already in ascending order.
    pub fn from_sorted(sorted: &[Duration]) -> Option<Self> {
        let (&min, &max) = (sorted.first()?, sorted.last()?);
        let total_nanos: u128 = sorted.iter().map(Duration::as_nanos).sum();
        let mean_nanos = total_nanos / sorted.len() as u128;
        Some(Self {
            count: sorted.len(),
            min,
            // The mean lies between min and max, so it fits whenever max does.
            mean: Duration::from_nanos(u64::try_from(mean_nanos).unwrap_or(u64::MAX)),
            p50: percentile(sorted, 0.50)?,
            p90: percentile(sorted, 0.90)?,
            p99: percentile(sorted, 0.99)?,
            p999: percentile(sorted, 0.999)?,
            max,
        })
    }
}

impl fmt::Display for Summary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "n={} min={} mean={} p50={} p90={} p99={} p99.9={} max={}",
            self.count,
            format_duration(self.min),
            format_duration(self.mean),
            format_duration(self.p50),
            format_duration(self.p90),
            format_duration(self.p99),
            format_duration(self.p999),
            format_duration(self.max),
        )
    }
}

/// Copies and sorts samples in ascending order.
pub fn sorted(samples: &[Duration]) -> Vec<Duration> {
    let mut sorted = samples.to_vec();
    sorted.sort_unstable();
    sorted
}

/// Nearest-rank percentile of ascending samples; `quantile` is in `0.0..=1.0`.
///
/// Returns `None` for empty input or a quantile outside the range.
pub fn percentile(sorted: &[Duration], quantile: f64) -> Option<Duration> {
    if sorted.is_empty() || !(0.0..=1.0).contains(&quantile) {
        return None;
    }
    // Rank is 1-based: the smallest value with at least `quantile` of samples at or below it.
    let rank = (quantile * sorted.len() as f64).ceil() as usize;
    sorted.get(rank.clamp(1, sorted.len()) - 1).copied()
}

/// Fraction of ascending samples at or below `limit`, the eCDF evaluated at `limit`.
pub fn fraction_at_or_below(sorted: &[Duration], limit: Duration) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    sorted.partition_point(|&sample| sample <= limit) as f64 / sorted.len() as f64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn millis(values: &[u64]) -> Vec<Duration> {
        values.iter().copied().map(Duration::from_millis).collect()
    }

    #[test]
    fn nearest_rank_returns_observed_values() {
        let samples = millis(&[10, 20, 30, 40]);
        assert_eq!(percentile(&samples, 0.0), Some(Duration::from_millis(10)));
        assert_eq!(percentile(&samples, 0.25), Some(Duration::from_millis(10)));
        assert_eq!(percentile(&samples, 0.26), Some(Duration::from_millis(20)));
        assert_eq!(percentile(&samples, 0.5), Some(Duration::from_millis(20)));
        assert_eq!(percentile(&samples, 1.0), Some(Duration::from_millis(40)));
        assert_eq!(percentile(&samples, 1.1), None);
        assert_eq!(percentile(&[], 0.5), None);
    }

    #[test]
    fn summary_reports_mean_and_tail_separately() {
        // One slow request in a hundred moves the mean but not the median.
        let mut samples = millis(&[10; 99]);
        samples.push(Duration::from_millis(1_000));
        let summary = Summary::from_samples(&samples).expect("non-empty");
        assert_eq!(summary.p50, Duration::from_millis(10));
        assert_eq!(summary.p99, Duration::from_millis(10));
        assert_eq!(summary.max, Duration::from_millis(1_000));
        assert_eq!(summary.mean, Duration::from_micros(19_900));
    }

    #[test]
    fn ecdf_counts_samples_at_or_below_limit() {
        let samples = millis(&[1, 2, 2, 4]);
        assert_eq!(
            fraction_at_or_below(&samples, Duration::from_millis(2)),
            0.75
        );
        assert_eq!(
            fraction_at_or_below(&samples, Duration::from_millis(0)),
            0.0
        );
        assert_eq!(
            fraction_at_or_below(&samples, Duration::from_millis(9)),
            1.0
        );
    }
}
