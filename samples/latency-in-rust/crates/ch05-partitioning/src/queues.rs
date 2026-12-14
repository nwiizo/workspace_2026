//! One FIFO server per partition with Poisson arrivals, simulated event by event.
//!
//! Each request has a partition; its latency is its wait in that partition's
//! queue plus a fixed service time. A partition offered more than one request
//! per service time falls behind for the rest of the run.

use std::time::Duration;

use rand::Rng;

/// Offers one arrival to a partition, returning its latency if admitted.
fn admit(
    free_at: &mut Duration,
    arrival: Duration,
    service: Duration,
    budget: Duration,
) -> Option<Duration> {
    let finish = (*free_at).max(arrival) + service;
    let latency = finish - arrival;
    if latency > budget {
        return None;
    }
    *free_at = finish;
    Some(latency)
}

/// Simulates `requests` arrivals at `rate_per_sec`, each routed by `route`.
/// Returns per-request `(partition, latency)`.
pub fn simulate(
    rng: &mut impl Rng,
    partitions: usize,
    rate_per_sec: f64,
    service: Duration,
    requests: usize,
    route: impl FnMut(&mut dyn rand::RngCore) -> usize,
) -> Vec<(usize, Duration)> {
    simulate_with_budget(
        rng,
        partitions,
        rate_per_sec,
        service,
        requests,
        Duration::MAX,
        route,
    )
    .filter_map(|(partition, latency)| Some((partition, latency?)))
    .collect()
}

/// Runs the same open-loop arrivals for any budget. Each offered request
/// appears once, including immediate rejections (`None`).
pub fn simulate_with_budget(
    rng: &mut impl Rng,
    partitions: usize,
    rate_per_sec: f64,
    service: Duration,
    requests: usize,
    budget: Duration,
    mut route: impl FnMut(&mut dyn rand::RngCore) -> usize,
) -> impl Iterator<Item = (usize, Option<Duration>)> {
    let mut free_at = vec![Duration::ZERO; partitions];
    let mut now = 0.0;
    (0..requests).map(move |_| {
        now += -(1.0 - rng.random::<f64>()).ln() / rate_per_sec;
        let partition = route(rng);
        let arrival = Duration::from_secs_f64(now);
        (
            partition,
            admit(&mut free_at[partition], arrival, service, budget),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;
    use rand::rngs::StdRng;

    #[test]
    fn deadline_includes_service_and_rejection_preserves_the_next_slot() {
        let ms = Duration::from_millis;
        let mut free_at = Duration::ZERO;
        let outcomes = [0, 0, 0, 1, 10].map(|at| admit(&mut free_at, ms(at), ms(1), ms(2)));
        assert_eq!(
            outcomes,
            [Some(ms(1)), Some(ms(2)), None, Some(ms(2)), Some(ms(1))]
        );
        assert_eq!(admit(&mut free_at, ms(20), ms(3), ms(2)), None);
        assert_eq!(free_at, ms(11));
    }

    #[test]
    fn a_long_job_can_displace_two_short_jobs_with_the_same_deadline() {
        // Shortest counterexample found by formal/Admission.lean and admission_count.qnt.
        let jobs = [2, 1, 1].map(Duration::from_millis);
        let budget = Duration::from_millis(2);
        let mut free_at = Duration::ZERO;
        let greedy = jobs.map(|s| admit(&mut free_at, Duration::ZERO, s, budget));
        assert_eq!(greedy, [Some(budget), None, None]);

        // Replay the same burst with the first job declined.
        let mut free_at = Duration::ZERO;
        assert_eq!(
            admit(&mut free_at, Duration::ZERO, jobs[1], budget),
            Some(jobs[1])
        );
        assert_eq!(
            admit(&mut free_at, Duration::ZERO, jobs[2], budget),
            Some(budget)
        );
    }

    #[test]
    fn replay_keeps_every_request_the_unbounded_fifo_finishes_on_time() {
        let service = Duration::from_millis(1);
        let budget = Duration::from_millis(5);
        let route = |r: &mut dyn rand::RngCore| (r.next_u32() % 2) as usize;
        let mut baseline_rng = StdRng::seed_from_u64(6);
        let mut limited_rng = baseline_rng.clone();
        let baseline = simulate(&mut baseline_rng, 2, 1_900.0, service, 2_000, route);
        let limited: Vec<_> =
            simulate_with_budget(&mut limited_rng, 2, 1_900.0, service, 2_000, budget, route)
                .collect();
        assert_eq!(limited.len(), baseline.len());
        assert!(limited.iter().any(|(_, result)| result.is_none()));
        for ((p, before), (q, after)) in baseline.into_iter().zip(limited) {
            assert_eq!(p, q);
            match after {
                Some(latency) => assert!(latency <= before && latency <= budget),
                None => assert!(before > budget),
            }
        }
    }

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
