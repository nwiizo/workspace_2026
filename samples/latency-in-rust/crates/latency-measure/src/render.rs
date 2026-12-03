//! Text renderings of a latency distribution: percentiles, histogram, and eCDF.

use std::fmt::Write as _;
use std::time::Duration;

use crate::summary::{Summary, fraction_at_or_below, percentile, sorted};

const BAR_WIDTH: usize = 40;

/// Formats a duration with a unit that keeps three significant digits readable.
pub fn format_duration(duration: Duration) -> String {
    let nanos = duration.as_nanos();
    if nanos < 1_000 {
        format!("{nanos}ns")
    } else if nanos < 1_000_000 {
        format!("{:.2}µs", nanos as f64 / 1e3)
    } else if nanos < 1_000_000_000 {
        format!("{:.2}ms", nanos as f64 / 1e6)
    } else {
        format!("{:.3}s", nanos as f64 / 1e9)
    }
}

/// Linear-bin histogram between the smallest and largest sample.
///
/// Empty bins are kept, because a gap before a few slow samples is how a
/// histogram shows tail latency.
pub fn render_histogram(samples: &[Duration], bins: usize) -> String {
    let sorted = sorted(samples);
    let (Some(&min), Some(&max)) = (sorted.first(), sorted.last()) else {
        return String::from("(no samples)\n");
    };
    let bins = bins.max(1);
    let width = (max - min).as_nanos() as f64 / bins as f64;
    let mut counts = vec![0usize; bins];
    for sample in &sorted {
        let index = if width == 0.0 {
            0
        } else {
            (((*sample - min).as_nanos() as f64 / width) as usize).min(bins - 1)
        };
        counts[index] += 1;
    }
    let peak = counts.iter().copied().max().unwrap_or(1).max(1);
    let mut out = String::new();
    for (index, count) in counts.iter().enumerate() {
        let low = min + Duration::from_nanos((width * index as f64) as u64);
        let high = min + Duration::from_nanos((width * (index + 1) as f64) as u64);
        let bar_len = if *count == 0 {
            0
        } else {
            (count * BAR_WIDTH).div_ceil(peak)
        };
        let _ = writeln!(
            out,
            "{:>10} - {:>10} | {count:>7} {}",
            format_duration(low),
            format_duration(high),
            "#".repeat(bar_len),
        );
    }
    out
}

/// eCDF evaluated at evenly spaced latencies: what share of requests finished within each limit.
pub fn render_ecdf(samples: &[Duration], points: usize) -> String {
    let sorted = sorted(samples);
    let (Some(&min), Some(&max)) = (sorted.first(), sorted.last()) else {
        return String::from("(no samples)\n");
    };
    let points = points.max(1);
    let step = (max - min).as_nanos() as f64 / points as f64;
    let mut out = String::new();
    for index in 0..=points {
        let limit = min + Duration::from_nanos((step * index as f64) as u64);
        let fraction = fraction_at_or_below(&sorted, limit);
        let _ = writeln!(
            out,
            "<= {:>10} | {:>7.3} {}",
            format_duration(limit),
            fraction,
            "#".repeat((fraction * BAR_WIDTH as f64).round() as usize),
        );
    }
    out
}

/// Summary, HdrHistogram-style percentile table, histogram, and eCDF in one report.
pub fn render_report(samples: &[Duration]) -> String {
    let sorted = sorted(samples);
    let Some(summary) = Summary::from_sorted(&sorted) else {
        return String::from("(no samples)\n");
    };
    let mut out = format!("{summary}\n\npercentiles\n");
    for quantile in [0.25, 0.5, 0.9, 0.99, 0.999, 0.9999, 1.0] {
        if let Some(value) = percentile(&sorted, quantile) {
            let _ = writeln!(
                out,
                "  {:>8} {:>10}",
                format!("{}%", quantile * 100.0),
                format_duration(value)
            );
        }
    }
    let _ = write!(out, "\nhistogram\n{}", render_histogram(&sorted, 20));
    let _ = write!(out, "\neCDF\n{}", render_ecdf(&sorted, 10));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_each_unit() {
        assert_eq!(format_duration(Duration::from_nanos(42)), "42ns");
        assert_eq!(format_duration(Duration::from_nanos(1_500)), "1.50µs");
        assert_eq!(format_duration(Duration::from_micros(2_250)), "2.25ms");
        assert_eq!(format_duration(Duration::from_millis(1_500)), "1.500s");
    }

    #[test]
    fn histogram_keeps_empty_bins_before_the_tail() {
        let mut samples = vec![Duration::from_millis(10); 9];
        samples.push(Duration::from_millis(100));
        let rendered = render_histogram(&samples, 3);
        let counts: Vec<&str> = rendered
            .lines()
            .map(|line| {
                line.split('|')
                    .nth(1)
                    .and_then(|rest| rest.split_whitespace().next())
                    .unwrap_or("")
            })
            .collect();
        assert_eq!(counts, ["9", "0", "1"]);
    }

    #[test]
    fn ecdf_reaches_one_at_max() {
        let samples: Vec<Duration> = (1..=4).map(Duration::from_millis).collect();
        let rendered = render_ecdf(&samples, 3);
        let last = rendered.lines().last().unwrap_or_default();
        assert!(last.contains("1.000"), "{rendered}");
    }
}
