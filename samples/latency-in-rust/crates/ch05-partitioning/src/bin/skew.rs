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
//! ```

use std::time::Duration;

use ch05_partitioning::partition::{by_hash, by_range, shares};
use ch05_partitioning::queues::simulate;
use ch05_partitioning::zipf::Zipf;
use latency_measure::{Summary, format_duration};
use rand::rngs::StdRng;
use rand::{RngCore, SeedableRng};

/// Picks the partition for one request.
type Route<'a> = Box<dyn Fn(&mut dyn RngCore) -> usize + 'a>;

const PARTITIONS: usize = 8;
const RATE: f64 = 5_000.0;
const REQUESTS: usize = 200_000;
const ZIP_SPACE: u64 = 100_000;

fn main() {
    let cities = Zipf::new(1_000, 1.0);
    let items = Zipf::new(100_000, 1.0);
    let zip = |rng: &mut dyn RngCore| {
        let city = cities.sample(&mut StdRngShim(rng)) as u64;
        city * 100 + u64::from(rng.next_u32() % 100)
    };
    let item = |rng: &mut dyn RngCore| items.sample(&mut StdRngShim(rng)) as u64;

    println!(
        "{PARTITIONS} partitions x 1,000 req/s, offered {RATE} req/s (62.5% average), {REQUESTS} requests"
    );
    println!(
        "{:<38} {:>7} {:>7} {:>10} {:>10} {:>10}",
        "scenario", "max", "min", "p50", "p99", "hot p99"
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
            Box::new(|r: &mut dyn RngCore| by_hash(item(r), PARTITIONS)),
        ),
        (
            "C. B + top 10 items split 8 ways",
            Box::new(|r: &mut dyn RngCore| {
                let key = item(r);
                if key < 10 {
                    by_hash(key * 1_000 + u64::from(r.next_u32() % 8), PARTITIONS)
                } else {
                    by_hash(key, PARTITIONS)
                }
            }),
        ),
        (
            "uniform keys, hash partitioning",
            Box::new(|r: &mut dyn RngCore| by_hash(r.next_u64(), PARTITIONS)),
        ),
    ];
    for (label, route) in cases {
        let mut rng = StdRng::seed_from_u64(5);
        let share = shares((0..REQUESTS).map(|_| route(&mut rng)), PARTITIONS);
        let hottest = share
            .iter()
            .enumerate()
            .max_by(|a, b| a.1.total_cmp(b.1))
            .map_or(0, |(i, _)| i);
        let mut rng = StdRng::seed_from_u64(6);
        let results = simulate(
            &mut rng,
            PARTITIONS,
            RATE,
            Duration::from_millis(1),
            REQUESTS,
            |r| route(r),
        );
        let all: Vec<Duration> = results.iter().map(|(_, d)| *d).collect();
        let hot: Vec<Duration> = results
            .iter()
            .filter(|(p, _)| *p == hottest)
            .map(|(_, d)| *d)
            .collect();
        let (Some(all), Some(hot)) = (Summary::from_samples(&all), Summary::from_samples(&hot))
        else {
            continue;
        };
        let max = share.iter().copied().fold(0.0, f64::max);
        let min = share.iter().copied().fold(1.0, f64::min);
        println!(
            "{label:<38} {:>6.1}% {:>6.1}% {:>10} {:>10} {:>10}",
            max * 100.0,
            min * 100.0,
            format_duration(all.p50),
            format_duration(all.p99),
            format_duration(hot.p99),
        );
    }
    println!(
        "\nmax/min: share of requests on the busiest/idlest partition; above 12.5% x 8 = 100% load the partition never catches up"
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
