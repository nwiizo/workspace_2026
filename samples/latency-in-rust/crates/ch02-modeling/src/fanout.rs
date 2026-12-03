//! Tail latency when one request waits for several sub-requests.
//!
//! Each sub-request is slow with probability `p`, independently. Waiting for
//! all `n` replies (parallel accumulation) is slow as soon as one reply is
//! slow. Waiting for the fastest `needed` replies (quorum accumulation) is slow
//! only when more than `n - needed` replies are slow.

/// Probability that at least one of `fanout` sub-requests is slow.
pub fn prob_any_slow(p: f64, fanout: u32) -> f64 {
    1.0 - (1.0 - p).powf(f64::from(fanout))
}

/// Probability that the `needed`-th fastest of `n` replies is slow, that is,
/// that at least `n - needed + 1` replies are slow.
///
/// `needed == n` equals [`prob_any_slow`]; `needed == 1` is `p^n`.
pub fn prob_quorum_slow(p: f64, n: u32, needed: u32) -> f64 {
    let needed = needed.clamp(1, n.max(1));
    let min_slow = n - needed + 1;
    (min_slow..=n)
        .map(|slow| {
            binomial(n, slow) * p.powf(f64::from(slow)) * (1.0 - p).powf(f64::from(n - slow))
        })
        .sum()
}

/// Majority quorum size, `n / 2 + 1`.
pub fn majority(n: u32) -> u32 {
    n / 2 + 1
}

fn binomial(n: u32, k: u32) -> f64 {
    let k = k.min(n - k);
    (0..k).fold(1.0, |acc, i| acc * f64::from(n - i) / f64::from(i + 1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(actual: f64, expected: f64, tolerance: f64) -> bool {
        (actual - expected).abs() < tolerance
    }

    #[test]
    fn tail_at_scale_examples_from_section_2_2() {
        // One slow reply in 100, fan-out 100: about 63% of requests are slow.
        assert!(close(prob_any_slow(0.01, 100), 0.634, 5e-4));
        // One in 10,000, fan-out 2,000: about 18%.
        assert!(close(prob_any_slow(0.0001, 2_000), 0.181, 5e-4));
    }

    #[test]
    fn quorum_reduces_to_known_cases() {
        let p: f64 = 0.01;
        assert!(close(prob_quorum_slow(p, 5, 5), prob_any_slow(p, 5), 1e-12));
        assert!(close(prob_quorum_slow(p, 5, 1), p.powi(5), 1e-15));
    }

    #[test]
    fn majority_quorum_hides_a_single_slow_replica() {
        let p: f64 = 0.01;
        // Three replicas, wait for two: slow only if two or three replicas are slow.
        let expected = 3.0 * p * p * (1.0 - p) + p.powi(3);
        assert!(close(prob_quorum_slow(p, 3, majority(3)), expected, 1e-15));
        assert!(prob_quorum_slow(p, 3, 2) < prob_any_slow(p, 1));
        assert!(prob_quorum_slow(p, 5, 3) < prob_quorum_slow(p, 3, 2));
    }

    #[test]
    fn majority_sizes() {
        assert_eq!([3, 4, 5].map(majority), [2, 3, 3]);
    }
}
