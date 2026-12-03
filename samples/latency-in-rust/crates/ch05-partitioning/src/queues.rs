//! One FIFO server per partition with Poisson arrivals, simulated event by event.
//!
//! Each request has a partition; its latency is its wait in that partition's
//! queue plus a fixed service time. A partition offered more than one request
//! per service time falls behind for the rest of the run.

use std::time::Duration;

use rand::Rng;

/// Simulates `requests` arrivals at `rate_per_sec`, each routed by `route`.
/// Returns per-request `(partition, latency)`.
pub fn simulate(
    rng: &mut impl Rng,
    partitions: usize,
    rate_per_sec: f64,
    service: Duration,
    requests: usize,
    mut route: impl FnMut(&mut dyn rand::RngCore) -> usize,
) -> Vec<(usize, Duration)> {
    let service = service.as_secs_f64();
    let mut free_at = vec![0.0f64; partitions];
    let mut now = 0.0;
    let mut out = Vec::with_capacity(requests);
    for _ in 0..requests {
        now += -(1.0 - rng.random::<f64>()).ln() / rate_per_sec;
        let partition = route(rng);
        let start = free_at[partition].max(now);
        free_at[partition] = start + service;
        out.push((partition, Duration::from_secs_f64(free_at[partition] - now)));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;
    use rand::rngs::StdRng;

    #[test]
    fn light_load_waits_little() {
        let mut rng = StdRng::seed_from_u64(1);
        let result = simulate(&mut rng, 4, 400.0, Duration::from_millis(1), 20_000, |r| {
            r.next_u32() as usize % 4
        });
        let mean: f64 = result.iter().map(|(_, d)| d.as_secs_f64()).sum::<f64>() / 20_000.0;
        // Utilization 10% per partition: mean close to the 1 ms service time.
        assert!(mean < 0.0012, "{mean}");
    }

    #[test]
    fn an_overloaded_partition_keeps_growing() {
        let mut rng = StdRng::seed_from_u64(2);
        // Everything to partition 0 at 1.5x its capacity.
        let result = simulate(&mut rng, 4, 1_500.0, Duration::from_millis(1), 3_000, |_| 0);
        assert!(result.last().map(|(_, d)| *d).unwrap_or_default() > Duration::from_millis(500));
    }
}
