//! Little's law on paper (figures 2.2 and 2.3) and on a running worker pool.
//!
//! The worker pool receives Poisson arrivals. A sampler thread reads the
//! number of requests in the system every millisecond, independently of the
//! latencies the workers record, so `C` and `T × L` are measured separately.
//!
//! ```sh
//! cargo run --release -p ch02-modeling --bin little
//! ```

use std::error::Error;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use ch02_modeling::little::{concurrency, simulate_steps};
use latency_measure::{Summary, flag, format_duration, sleep_until};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

struct Measured {
    throughput: f64,
    latency: Summary,
    sampled_concurrency: f64,
}

fn main() -> Result<(), Box<dyn Error>> {
    let workers: usize = flag("workers", 4)?;
    let service = Duration::from_millis(flag("service-ms", 10)?);
    let duration = Duration::from_millis(flag("duration-ms", 3_000)?);

    print_steps("figure 2.2: 2 tasks/step, 1 processor", 1);
    print_steps("figure 2.3: 2 tasks/step, 2 processors", 2);
    println!(
        "book example: 1,000 req/s x 50 ms = {} requests in the system\n",
        concurrency(1_000.0, 0.050)
    );

    println!(
        "worker pool: {workers} workers, service = sleep({}), Poisson arrivals, {} per rate",
        format_duration(service),
        format_duration(duration)
    );
    println!(
        "{:>6} {:>8} {:>9} {:>9} {:>9} {:>7} {:>7} {:>6}",
        "rate/s", "T req/s", "mean L", "p99 L", "1/T", "C", "T x L", "C/TxL"
    );
    for rate in [100.0, 200.0, 300.0, 340.0] {
        let measured = run_pool(workers, service, rate, duration).ok_or("no request completed")?;
        let predicted = measured.throughput * measured.latency.mean.as_secs_f64();
        println!(
            "{rate:>6.0} {:>8.1} {:>9} {:>9} {:>9} {:>7.2} {:>7.2} {:>6.3}",
            measured.throughput,
            format_duration(measured.latency.mean),
            format_duration(measured.latency.p99),
            format_duration(Duration::from_secs_f64(1.0 / measured.throughput)),
            measured.sampled_concurrency,
            predicted,
            measured.sampled_concurrency / predicted,
        );
    }
    Ok(())
}

fn print_steps(title: &str, processors: u32) {
    println!("{title}");
    for step in simulate_steps(2, 3, processors, 6) {
        println!(
            "  step {}: queued {} executing {}",
            step.step, step.queued, step.executed
        );
    }
    println!();
}

/// Returns `None` when no request completed.
fn run_pool(workers: usize, service: Duration, rate: f64, duration: Duration) -> Option<Measured> {
    let (sender, receiver) = mpsc::channel::<Instant>();
    let receiver = Mutex::new(receiver);
    let in_system = AtomicUsize::new(0);
    let sampling = AtomicBool::new(true);
    let mut rng = StdRng::seed_from_u64(rate.to_bits());

    thread::scope(|scope| {
        let sampler = scope.spawn(|| {
            let (mut total, mut readings) = (0usize, 0usize);
            while sampling.load(Ordering::Relaxed) {
                total += in_system.load(Ordering::Relaxed);
                readings += 1;
                thread::sleep(Duration::from_millis(1));
            }
            total as f64 / readings.max(1) as f64
        });
        let pool: Vec<_> = (0..workers)
            .map(|_| {
                scope.spawn(|| {
                    let mut latencies = Vec::new();
                    loop {
                        // Hold the lock only while taking the next request.
                        let next = receiver.lock().map(|receiver| receiver.recv());
                        let Ok(Ok(arrived)) = next else { break };
                        thread::sleep(service);
                        latencies.push(arrived.elapsed());
                        in_system.fetch_sub(1, Ordering::Relaxed);
                    }
                    latencies
                })
            })
            .collect();

        let started = Instant::now();
        let mut next_arrival = started;
        while next_arrival < started + duration {
            sleep_until(next_arrival);
            in_system.fetch_add(1, Ordering::Relaxed);
            if sender.send(Instant::now()).is_err() {
                break;
            }
            // Exponential gaps give Poisson arrivals with the requested mean rate.
            let gap = -(1.0 - rng.random::<f64>()).ln() / rate;
            next_arrival += Duration::from_secs_f64(gap);
        }
        drop(sender);

        let latencies: Vec<Duration> = pool
            .into_iter()
            .flat_map(|worker| worker.join().unwrap_or_default())
            .collect();
        let elapsed = started.elapsed();
        sampling.store(false, Ordering::Relaxed);
        let sampled_concurrency = sampler.join().unwrap_or(f64::NAN);

        Summary::from_samples(&latencies).map(|latency| Measured {
            throughput: latencies.len() as f64 / elapsed.as_secs_f64(),
            latency,
            sampled_concurrency,
        })
    })
}
