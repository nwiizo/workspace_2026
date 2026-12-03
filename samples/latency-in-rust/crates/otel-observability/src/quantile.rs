//! Percentile estimates from aggregated histograms.
//!
//! A backend never sees the raw measurements, only bucket counts, so every
//! percentile it reports is reconstructed from them.

/// Estimate from explicit buckets, interpolating linearly inside the bucket
/// that holds the rank, as Prometheus `histogram_quantile` does.
///
/// `bounds` are the upper bounds of the finite buckets; `counts` has one more
/// entry for the overflow bucket. A rank in the overflow bucket returns the
/// highest finite bound, and a rank in the first bucket starts from 0 when that
/// bucket's bound is positive.
pub fn explicit(bounds: &[f64], counts: &[u64], quantile: f64) -> Option<f64> {
    let total: u64 = counts.iter().sum();
    if total == 0 || counts.len() != bounds.len() + 1 {
        return None;
    }
    let rank = quantile.clamp(0.0, 1.0) * total as f64;
    let mut cumulative = 0u64;
    for (index, &count) in counts.iter().enumerate() {
        let before = cumulative;
        cumulative += count;
        if (cumulative as f64) < rank || count == 0 {
            continue;
        }
        if index == bounds.len() {
            return bounds.last().copied();
        }
        let upper = bounds[index];
        let lower = if index == 0 {
            if upper > 0.0 { 0.0 } else { return Some(upper) }
        } else {
            bounds[index - 1]
        };
        let within = (rank - before as f64) / count as f64;
        return Some(lower + (upper - lower) * within);
    }
    bounds.last().copied()
}

/// Estimate from a base-2 exponential histogram: the midpoint of the bucket
/// holding the rank. Bucket `offset + i` covers `(base^k, base^(k+1)]` with
/// `base = 2^(2^-scale)`.
pub fn exponential(
    scale: i8,
    zero_count: u64,
    offset: i32,
    counts: &[u64],
    quantile: f64,
) -> Option<f64> {
    let total = zero_count + counts.iter().sum::<u64>();
    if total == 0 {
        return None;
    }
    let rank = quantile.clamp(0.0, 1.0) * total as f64;
    if rank <= zero_count as f64 && zero_count > 0 {
        return Some(0.0);
    }
    let base = 2f64.powf(2f64.powi(-i32::from(scale)));
    let mut cumulative = zero_count;
    for (i, &count) in counts.iter().enumerate() {
        cumulative += count;
        if (cumulative as f64) >= rank && count > 0 {
            let index = offset + i32::try_from(i).ok()?;
            let lower = base.powi(index);
            return Some((lower + lower * base) / 2.0);
        }
    }
    None
}

/// Worst-case relative error of the midpoint of a base-2 exponential bucket.
pub fn exponential_relative_error(scale: i8) -> f64 {
    let base = 2f64.powf(2f64.powi(-i32::from(scale)));
    (base - 1.0) / (base + 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interpolates_inside_the_bucket() {
        // 10 values in (0, 5], 10 in (5, 10].
        let bounds = [0.0, 5.0, 10.0];
        let counts = [0, 10, 10, 0];
        assert_eq!(explicit(&bounds, &counts, 0.5), Some(5.0));
        assert_eq!(explicit(&bounds, &counts, 0.75), Some(7.5));
        assert_eq!(explicit(&bounds, &counts, 0.25), Some(2.5));
    }

    #[test]
    fn values_all_in_the_first_bucket_read_as_its_interpolated_bound() {
        // Every request took 0.2 ms, recorded in seconds with a 5 ms first bucket.
        let bounds = [0.005, 0.01];
        let counts = [1_000, 0, 0];
        let p99 = explicit(&bounds, &counts, 0.99).expect("non-empty");
        assert!((p99 - 0.00495).abs() < 1e-12, "{p99}");
    }

    #[test]
    fn overflow_bucket_returns_the_highest_bound() {
        let bounds = [1.0, 2.0];
        let counts = [0, 0, 5];
        assert_eq!(explicit(&bounds, &counts, 0.99), Some(2.0));
    }

    #[test]
    fn exponential_midpoint_stays_within_the_error_bound() {
        // Scale 3: base = 2^(1/8). The value 1.5 falls in bucket floor(log_base(1.5)).
        let scale = 3;
        let base = 2f64.powf(1.0 / 8.0);
        let index = (1.5f64.ln() / base.ln()).ceil() as i32 - 1;
        let estimate = exponential(scale, 0, index, &[1], 0.5).expect("non-empty");
        let error = (estimate - 1.5).abs() / 1.5;
        assert!(error <= exponential_relative_error(scale), "{estimate}");
    }

    #[test]
    fn zero_bucket_answers_zero() {
        assert_eq!(exponential(0, 5, 0, &[1], 0.5), Some(0.0));
    }
}
