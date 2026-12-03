//! Tail latency under parallel and quorum accumulation (sections 2.2 and 2.4).
//!
//! 1. Closed-form probabilities for the book's examples.
//! 2. A Monte Carlo check of the same numbers.
//! 3. Real fan-out on Tokio timers: each request spawns `N` sleeping tasks and
//!    waits for all of them, or for a majority.
//!
//! ```sh
//! cargo run --release -p ch02-modeling --bin fanout
//! ```

use std::error::Error;
use std::time::Duration;

use ch02_modeling::fanout::{majority, prob_any_slow, prob_quorum_slow};
use latency_measure::{Summary, flag, format_duration};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use tokio::task::JoinSet;
use tokio::time::Instant;

fn main() -> Result<(), Box<dyn Error>> {
    let slow_p: f64 = flag("slow-p", 0.01)?;
    let requests: u32 = flag("requests", 300)?;
    let base = Duration::from_millis(flag("base-ms", 1)?);
    let slow = Duration::from_millis(flag("slow-ms", 50)?);

    println!("P(request waits for a slow reply) = 1 - (1 - p)^N");
    println!("{:>8} {:>8} {:>8} {:>8} {:>8}", "p \\ N", 1, 10, 100, 2_000);
    for p in [0.01, 0.001, 0.0001] {
        print!("{p:>8}");
        for n in [1, 10, 100, 2_000] {
            print!(" {:>7.1}%", prob_any_slow(p, n) * 100.0);
        }
        println!();
    }

    println!("\nMonte Carlo (independent replies)");
    let mut rng = StdRng::seed_from_u64(2013);
    for (p, n, trials) in [(0.01, 100, 100_000), (0.0001, 2_000, 20_000)] {
        let hits = (0..trials)
            .filter(|_| (0..n).any(|_| rng.random::<f64>() < p))
            .count();
        println!(
            "  p={p} N={n}: simulated {:.1}% vs formula {:.1}% ({trials} requests)",
            hits as f64 / f64::from(trials) * 100.0,
            prob_any_slow(p, n) * 100.0
        );
    }

    println!("\nquorum accumulation, p = {slow_p}");
    println!(
        "{:>3} {:>7} {:>12} {:>12}",
        "n", "needed", "P(slow)", "vs one reply"
    );
    for n in [1, 3, 5] {
        for needed in [n, majority(n)] {
            let probability = prob_quorum_slow(slow_p, n, needed);
            println!(
                "{n:>3} {needed:>7} {probability:>12.6} {:>11.3}x",
                probability / slow_p
            );
            if n == 1 {
                break;
            }
        }
    }

    println!(
        "\nTokio fan-out: sleep {} or, with p = {slow_p}, {}; {requests} requests, one every 2 ms",
        format_duration(base),
        format_duration(slow)
    );
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_time()
        .build()?;
    let threshold = (base + slow) / 2;
    for (n, needed) in [(1, 1), (10, 10), (100, 100), (3, 3), (3, 2), (5, 5), (5, 3)] {
        for p in [0.0, slow_p] {
            let config = FanOut {
                n,
                needed,
                p,
                base,
                slow,
            };
            let latencies = runtime.block_on(run_requests(config, requests));
            let summary = Summary::from_samples(&latencies).ok_or("no requests completed")?;
            let over = latencies
                .iter()
                .filter(|&&latency| latency > threshold)
                .count();
            println!(
                "  N={n:<3} wait={needed:<3} p={p:<5} p50={:>8} p99={:>8} max={:>8}  >{}: {:>5.1}% (formula {:>5.1}%)",
                format_duration(summary.p50),
                format_duration(summary.p99),
                format_duration(summary.max),
                format_duration(threshold),
                over as f64 / latencies.len() as f64 * 100.0,
                prob_quorum_slow(p, n, needed) * 100.0,
            );
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy)]
struct FanOut {
    n: u32,
    needed: u32,
    p: f64,
    base: Duration,
    slow: Duration,
}

/// Starts one request every 2 ms and returns each request's latency.
async fn run_requests(config: FanOut, requests: u32) -> Vec<Duration> {
    let started = Instant::now();
    let mut in_flight = JoinSet::new();
    for index in 0..requests {
        tokio::time::sleep_until(started + Duration::from_millis(2) * index).await;
        let rng = StdRng::seed_from_u64(u64::from(index));
        in_flight.spawn(one_request(config, rng));
    }
    in_flight.join_all().await
}

/// Spawns `n` sub-requests and returns the time until `needed` of them finished.
async fn one_request(config: FanOut, mut rng: StdRng) -> Duration {
    let began = Instant::now();
    let mut replies = JoinSet::new();
    for _ in 0..config.n {
        let delay = if rng.random::<f64>() < config.p {
            config.slow
        } else {
            config.base
        };
        replies.spawn(tokio::time::sleep(delay));
    }
    for _ in 0..config.needed {
        if replies.join_next().await.is_none() {
            break;
        }
    }
    // Dropping `replies` cancels the sub-requests a quorum did not wait for.
    began.elapsed()
}
