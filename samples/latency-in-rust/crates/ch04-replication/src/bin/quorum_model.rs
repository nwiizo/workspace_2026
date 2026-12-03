//! Quorum placement and leaderless read staleness (sections 4.4.3, 4.6, 4.7).
//!
//! Part 1 places replicas at assumed distances (same zone 1 ms, another zone
//! 2 ms, nearby region 10 ms, another continent 100 ms round trip) and reports
//! the majority-write latency and tolerated failures.
//!
//! Part 2 simulates a leaderless store with N = 3. A write reaches each
//! replica after an exponential lag (mean 5 ms) plus a 100 ms delay on 1% of
//! deliveries; the write is acknowledged after W replicas have it. A read
//! contacts R random replicas `t` after the acknowledgement and is stale when
//! none of them has the write.
//!
//! ```sh
//! cargo run --release -p ch04-replication --bin quorum_model
//! ```

use std::time::Duration;

use ch04_replication::quorum::{majority_acks, tolerated_failures, wait_for};
use latency_measure::format_duration;
use rand::rngs::StdRng;
use rand::seq::SliceRandom;
use rand::{Rng, SeedableRng};

fn main() {
    let ms = Duration::from_millis;
    println!("majority writes by placement (primary counts as one node)");
    println!(
        "{:<44} {:>5} {:>9} {:>9}",
        "replicas (RTT from primary)", "nodes", "write", "tolerates"
    );
    for (label, rtts) in [
        ("zone, zone", vec![ms(1), ms(2)]),
        ("zone, other continent", vec![ms(1), ms(100)]),
        ("region, other continent", vec![ms(10), ms(100)]),
        ("zone, zone, region", vec![ms(1), ms(2), ms(10)]),
        (
            "zone, region, other continent",
            vec![ms(1), ms(10), ms(100)],
        ),
        (
            "zone, zone, region, other continent",
            vec![ms(1), ms(2), ms(10), ms(100)],
        ),
        (
            "region, region, continent, continent",
            vec![ms(10), ms(10), ms(100), ms(100)],
        ),
    ] {
        let nodes = rtts.len() + 1;
        let write = wait_for(&rtts, majority_acks(nodes)).unwrap_or_default();
        println!(
            "{label:<44} {nodes:>5} {:>9} {:>9}",
            format_duration(write),
            format!("{} node", tolerated_failures(nodes))
        );
    }

    println!("\nleaderless N=3: share of stale reads, 200,000 trials per cell");
    let times = [0u64, 1, 5, 20];
    print!("{:<10}", "R, W");
    for t in times {
        print!(" {:>12}", format!("t={t}ms"));
    }
    println!();
    let mut rng = StdRng::seed_from_u64(4);
    for (r, w) in [(1, 1), (1, 2), (2, 1), (2, 2), (1, 3), (3, 1)] {
        print!(
            "{:<10}",
            format!("{r}, {w}{}", if r + w > 3 { " *" } else { "" })
        );
        for t in times {
            let stale = (0..200_000)
                .filter(|_| is_stale(&mut rng, r, w, ms(t)))
                .count();
            print!(" {:>11.2}%", stale as f64 / 200_000.0 * 100.0);
        }
        println!();
    }
    println!("* R + W > N: read and write quorums always overlap");
}

fn is_stale(rng: &mut StdRng, r: usize, w: usize, after_ack: Duration) -> bool {
    let mut lags: Vec<Duration> = (0..3)
        .map(|_| {
            let mut lag = -5.0 * (1.0 - rng.random::<f64>()).ln();
            if rng.random::<f64>() < 0.01 {
                lag += 100.0;
            }
            Duration::from_secs_f64(lag / 1e3)
        })
        .collect();
    let mut sorted = lags.clone();
    sorted.sort_unstable();
    let read_at = sorted[w - 1] + after_ack;
    lags.shuffle(rng);
    lags.iter().take(r).all(|&lag| lag > read_at)
}
