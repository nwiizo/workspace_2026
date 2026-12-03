//! Amdahl's law: `speedup = 1 / ((1 - P) + P / N)`.

/// Theoretical speedup when `parallel_fraction` of the work runs on `units` units.
pub fn speedup(parallel_fraction: f64, units: u32) -> f64 {
    1.0 / ((1.0 - parallel_fraction) + parallel_fraction / f64::from(units.max(1)))
}

/// Limit of [`speedup`] as the number of units grows without bound.
pub fn ceiling(parallel_fraction: f64) -> f64 {
    1.0 / (1.0 - parallel_fraction)
}

/// The order endpoint of section 2.1.2: parse and validate (5 ms), look up the
/// database (15 ms, parallelizable), calculate and insert the order (30 ms).
pub const ORDER_STEPS_MS: [(&str, f64, bool); 3] = [
    ("parse and validate", 5.0, false),
    ("database lookup", 15.0, true),
    ("calculate and insert", 30.0, false),
];

/// Parallelizable share of the order endpoint's serial runtime.
pub fn order_parallel_fraction() -> f64 {
    let total: f64 = ORDER_STEPS_MS.iter().map(|(_, ms, _)| ms).sum();
    let parallel: f64 = ORDER_STEPS_MS
        .iter()
        .filter(|(_, _, parallel)| *parallel)
        .map(|(_, ms, _)| ms)
        .sum();
    parallel / total
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(actual: f64, expected: f64) -> bool {
        (actual - expected).abs() < 5e-4
    }

    #[test]
    fn order_endpoint_matches_the_book() {
        let p = order_parallel_fraction();
        assert!(close(p, 0.3));
        assert!(close(speedup(p, 2), 1.176), "book: 1.2");
        assert!(close(speedup(p, 8), 1.356), "book: 1.35");
        assert!(close(speedup(p, 16), 1.391), "book: 1.4 at 16 CPUs");
        // The bound the book rounds to 1.4 is 1/0.7, which 16 CPUs do not reach.
        assert!(close(ceiling(p), 1.429));
    }

    #[test]
    fn figure_2_4_ceilings() {
        assert!(close(ceiling(0.5), 2.0));
        assert!(close(ceiling(0.95), 20.0));
        assert!(close(speedup(0.95, 200), 18.265));
    }
}
