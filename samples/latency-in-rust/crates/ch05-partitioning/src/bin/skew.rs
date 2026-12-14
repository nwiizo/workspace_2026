//! Hot partitions from skewed keys and skewed access (sections 5.2.1, 5.5).
//!
//! Eight partitions, each a FIFO server that takes 1 ms per request (1,000
//! requests/s), offered 5,000 requests/s in total: 62.5% average utilization.
//!
//! A. Data skew: user zip codes. 1,000 cities follow a Zipf (s = 1) population
//!    and each owns 100 consecutive zip codes, so big cities sit at low zips.
//! B. Access skew: 100,000 items requested with Zipf (s = 1) popularity.
//! C. Access skew with the 10 hottest items split across 8 sub-keys each.
//!
//! ```sh
//! cargo run --release -p ch05-partitioning --bin skew
//! cargo run --release -p ch05-partitioning --bin skew -- --budget-ms 5 --seed 6
//! ```

use std::time::Duration;

use ch05_partitioning::partition::{by_hash, by_range, shares};
use ch05_partitioning::queues::simulate_with_budget;
use ch05_partitioning::zipf::Zipf;
use latency_measure::{ArgError, Summary, flag, format_duration};
use rand::rngs::StdRng;
use rand::{RngCore, SeedableRng};

/// Picks the partition for one request.
type Route<'a> = Box<dyn Fn(&mut dyn RngCore) -> usize + 'a>;

const PARTITIONS: usize = 8;
const RATE: f64 = 5_000.0;
const REQUESTS: usize = 200_000;
const ZIP_SPACE: u64 = 100_000;
fn main() -> Result<(), ArgError> {
    let budget_ms = flag("budget-ms", 10u64)?;
    let deadline = Duration::from_millis(budget_ms);
    let seed = flag("seed", 6u64)?;
    let cities = Zipf::new(1_000, 1.0);
    let items = Zipf::new(100_000, 1.0);
    let zip = |rng: &mut dyn RngCore| {
        let city = cities.sample(&mut StdRngShim(rng)) as u64;
        city * 100 + u64::from(rng.next_u32() % 100)
    };
    let zipf_partition = |rng: &mut dyn RngCore, split_hot: bool| {
        let key = items.sample(&mut StdRngShim(rng)) as u64;
        // Draw even for the unsplit case so B and C see identical keys and arrival times.
        let shard = u64::from(rng.next_u32() % 8);
        let key = if split_hot && key < 10 {
            key * 1_000 + shard
        } else {
            key
        };
        by_hash(key, PARTITIONS)
    };

    println!(
        "{PARTITIONS} partitions x 1,000 req/s, offered {RATE} req/s (62.5% average), {REQUESTS} requests, deadline {budget_ms} ms, seed {seed}"
    );
    println!(
        "{:<38} {:<7} {:>7} {:>7} {:>8} {:>7} {:>8} {:>10} {:>10} {:>10}",
        "scenario", "admit", "max", "min", "on time", "late", "rejected", "p50", "p99", "hot p99"
    );
    let cases: [(&str, Route); 5] = [
        (
            "A. zip codes, range partitioning",
            Box::new(|r: &mut dyn RngCore| by_range(zip(r), ZIP_SPACE, PARTITIONS)),
        ),
        (
            "A. zip codes, hash partitioning",
            Box::new(|r: &mut dyn RngCore| by_hash(zip(r), PARTITIONS)),
        ),
        (
            "B. Zipf items, hash partitioning",
            Box::new(|r| zipf_partition(r, false)),
        ),
        (
            "C. B + top 10 items split 8 ways",
            Box::new(|r| zipf_partition(r, true)),
        ),
        (
            "uniform keys, hash partitioning",
            Box::new(|r: &mut dyn RngCore| by_hash(r.next_u64(), PARTITIONS)),
        ),
    ];
    for (label, route) in cases {
        for budget in [None, Some(deadline)] {
            report(label, &route, budget, deadline, seed);
        }
    }
    println!(
        "\nmax/min: share of offered requests; above 20% one partition receives more than its 1,000 req/s capacity. Percentiles include completed requests only."
    );
    Ok(())
}

fn report(label: &str, route: &Route<'_>, budget: Option<Duration>, deadline: Duration, seed: u64) {
    let mut rng = StdRng::seed_from_u64(seed);
    let results: Vec<_> = simulate_with_budget(
        &mut rng,
        PARTITIONS,
        RATE,
        Duration::from_millis(1),
        REQUESTS,
        budget.unwrap_or(Duration::MAX),
        route,
    )
    .collect();
    let share = shares(results.iter().map(|&(p, _)| p), PARTITIONS);
    let hottest = share
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.total_cmp(b.1))
        .map_or(0, |(i, _)| i);
    let all: Vec<_> = results.iter().filter_map(|&(_, latency)| latency).collect();
    let hot: Vec<_> = results
        .iter()
        .filter(|(p, _)| *p == hottest)
        .filter_map(|&(_, latency)| latency)
        .collect();
    let on_time = all.iter().filter(|&&latency| latency <= deadline).count();
    let late = all.len() - on_time;
    let rejected = results.len() - all.len();
    let all = Summary::from_samples(&all);
    let hot = Summary::from_samples(&hot);
    let show = |d: Option<Duration>| d.map(format_duration).unwrap_or_else(|| "-".into());
    let policy = if budget.is_some() { "bounded" } else { "all" };
    println!(
        "{label:<38} {policy:<7} {:>6.1}% {:>6.1}% {on_time:>8} {late:>7} {rejected:>8} {:>10} {:>10} {:>10}",
        share[hottest] * 100.0,
        share.iter().copied().fold(1.0, f64::min) * 100.0,
        show(all.map(|s| s.p50)),
        show(all.map(|s| s.p99)),
        show(hot.map(|s| s.p99)),
    );
}

/// Lets the `Rng` extension methods run on a `&mut dyn RngCore`.
struct StdRngShim<'a>(&'a mut dyn RngCore);

impl RngCore for StdRngShim<'_> {
    fn next_u32(&mut self) -> u32 {
        self.0.next_u32()
    }
    fn next_u64(&mut self) -> u64 {
        self.0.next_u64()
    }
    fn fill_bytes(&mut self, dst: &mut [u8]) {
        self.0.fill_bytes(dst);
    }
}
