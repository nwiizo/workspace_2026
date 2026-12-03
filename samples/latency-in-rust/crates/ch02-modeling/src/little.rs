//! Little's law, `C = T × L`: concurrency equals throughput times mean latency.
//!
//! `C` is the average number of requests inside the system, waiting or being
//! served. The law holds for long-run averages of any stable system; it does
//! not say that `L` stays fixed when `C` grows.

/// Average requests in the system for a throughput (per second) and mean latency (seconds).
pub fn concurrency(throughput_per_sec: f64, mean_latency_secs: f64) -> f64 {
    throughput_per_sec * mean_latency_secs
}

/// Mean latency (seconds) implied by a concurrency and a throughput (per second).
pub fn mean_latency(concurrency: f64, throughput_per_sec: f64) -> f64 {
    concurrency / throughput_per_sec
}

/// One time step of the task queue in figures 2.2 and 2.3.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Step {
    pub step: u32,
    /// Tasks in the queue after this step's arrivals, including those being executed.
    pub queued: u32,
    /// Tasks executed during this step.
    pub executed: u32,
}

/// Tasks arrive `arrivals` per step for the first `arrival_steps` steps;
/// `processors` each execute one task per step.
pub fn simulate_steps(arrivals: u32, arrival_steps: u32, processors: u32, steps: u32) -> Vec<Step> {
    let mut backlog = 0;
    (1..=steps)
        .map(|step| {
            if step <= arrival_steps {
                backlog += arrivals;
            }
            let queued = backlog;
            let executed = backlog.min(processors);
            backlog -= executed;
            Step {
                step,
                queued,
                executed,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn book_example_gives_fifty_concurrent_requests() {
        let c = concurrency(1_000.0, 0.050);
        assert!((c - 50.0).abs() < 1e-9);
        assert!((mean_latency(c, 1_000.0) - 0.050).abs() < 1e-12);
    }

    #[test]
    fn mean_latency_is_inverse_throughput_only_at_concurrency_one() {
        assert!((mean_latency(1.0, 20.0) - 1.0 / 20.0).abs() < 1e-12);
        // Same throughput with four requests in flight: latency is four times 1/T.
        assert!((mean_latency(4.0, 20.0) - 4.0 / 20.0).abs() < 1e-12);
    }

    #[test]
    fn one_processor_falls_behind_two_tasks_per_step() {
        let steps = simulate_steps(2, 3, 1, 3);
        let queued: Vec<u32> = steps.iter().map(|step| step.queued).collect();
        // Figure 2.2: two tasks at step 1, three at step 2, and one more each step.
        assert_eq!(queued, [2, 3, 4]);
        assert!(steps.iter().all(|step| step.executed == 1));
    }

    #[test]
    fn two_processors_keep_the_queue_constant() {
        let steps = simulate_steps(2, 3, 2, 3);
        assert!(
            steps
                .iter()
                .all(|step| step.queued == 2 && step.executed == 2)
        );
    }

    #[test]
    fn backlog_drains_after_arrivals_stop() {
        let steps = simulate_steps(2, 3, 1, 7);
        let queued: Vec<u32> = steps.iter().map(|step| step.queued).collect();
        assert_eq!(queued, [2, 3, 4, 3, 2, 1, 0]);
    }
}
