//! Amdahl's law on paper and with CPU-bound threads.
//!
//! The measured run keeps a serial part on the calling thread and splits the
//! parallel part across `N` threads in two ways: equal static shares, and many
//! small chunks taken from a shared counter. On a CPU with cores of different
//! speeds, the static split waits for the slowest share.
//!
//! ```sh
//! cargo run --release -p ch02-modeling --bin amdahl
//! ```

use std::error::Error;
use std::hint::black_box;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use ch02_modeling::amdahl::{ORDER_STEPS_MS, ceiling, order_parallel_fraction, speedup};
use latency_measure::{flag, format_duration};

const THREAD_COUNTS: [u32; 10] = [1, 2, 3, 4, 5, 6, 7, 8, 12, 16];
const DYNAMIC_CHUNKS: usize = 512;

#[derive(Debug, Clone, Copy)]
enum Split {
    Static,
    Dynamic,
}

fn main() -> Result<(), Box<dyn Error>> {
    let total_ms: f64 = flag("total-ms", 100.0)?;
    let repeats: usize = flag("repeats", 5)?;

    println!("order endpoint (section 2.1.2)");
    for (step, ms, parallel) in ORDER_STEPS_MS {
        println!(
            "  {step:<22} {ms:>4} ms {}",
            if parallel { "parallel" } else { "serial" }
        );
    }
    let p = order_parallel_fraction();
    print!("  P = {p:.2}:");
    for n in [2, 8, 16, 64] {
        print!(" N={n} -> {:.3}", speedup(p, n));
    }
    println!("  ceiling {:.3}\n", ceiling(p));

    let iterations_per_ms = calibrate();
    println!("calibration: {iterations_per_ms:.0} iterations/ms on the main thread");
    // Equal work on 8 threads at once: a spread here means the cores differ in speed.
    let share = (20.0 * iterations_per_ms) as u64;
    let times: Vec<String> = per_thread_times(8, share)
        .into_iter()
        .map(format_duration)
        .collect();
    println!("8 threads x 20 ms of work each, per-thread time: {times:?}\n");

    println!("CPU-bound run: serial-equivalent {total_ms} ms, {repeats} repeats, median wall time");
    for parallel_fraction in [p, 0.95] {
        let serial = (total_ms * (1.0 - parallel_fraction) * iterations_per_ms) as u64;
        let parallel = (total_ms * parallel_fraction * iterations_per_ms) as u64;
        let baseline = median_run(1, serial, parallel, Split::Static, repeats);
        println!(
            "P = {parallel_fraction:.2} (1 thread: {})",
            format_duration(baseline)
        );
        println!(
            "  {:>3} {:>8} {:>8} {:>8}",
            "N", "Amdahl", "static", "dynamic"
        );
        for n in THREAD_COUNTS {
            let measured = |split| {
                baseline.as_secs_f64()
                    / median_run(n, serial, parallel, split, repeats).as_secs_f64()
            };
            println!(
                "  {n:>3} {:>8.2} {:>8.2} {:>8.2}",
                speedup(parallel_fraction, n),
                measured(Split::Static),
                measured(Split::Dynamic),
            );
        }
    }
    Ok(())
}

/// Runs the same work on `threads` threads at once; returns each thread's time, sorted.
fn per_thread_times(threads: usize, iterations: u64) -> Vec<Duration> {
    let mut times: Vec<Duration> = thread::scope(|scope| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                scope.spawn(|| {
                    let started = Instant::now();
                    spin_work(iterations);
                    started.elapsed()
                })
            })
            .collect();
        workers
            .into_iter()
            .filter_map(|worker| worker.join().ok())
            .collect()
    });
    times.sort_unstable();
    times
}

/// A dependent xorshift chain the compiler cannot shorten or vectorize.
fn spin_work(iterations: u64) -> u64 {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    for _ in 0..black_box(iterations) {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
    }
    black_box(x)
}

fn calibrate() -> f64 {
    const ITERATIONS: u64 = 50_000_000;
    spin_work(ITERATIONS / 10);
    let started = Instant::now();
    spin_work(ITERATIONS);
    ITERATIONS as f64 / (started.elapsed().as_secs_f64() * 1e3)
}

fn median_run(threads: u32, serial: u64, parallel: u64, split: Split, repeats: usize) -> Duration {
    let mut times: Vec<Duration> = (0..repeats.max(1))
        .map(|_| {
            let started = Instant::now();
            spin_work(serial);
            run_parallel(threads, parallel, split);
            started.elapsed()
        })
        .collect();
    times.sort_unstable();
    times[times.len() / 2]
}

fn run_parallel(threads: u32, iterations: u64, split: Split) {
    let threads = usize::try_from(threads.max(1)).unwrap_or(1);
    let next_chunk = AtomicUsize::new(0);
    thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(|| match split {
                Split::Static => {
                    spin_work(iterations / threads as u64);
                }
                Split::Dynamic => {
                    while next_chunk.fetch_add(1, Ordering::Relaxed) < DYNAMIC_CHUNKS {
                        spin_work(iterations / DYNAMIC_CHUNKS as u64);
                    }
                }
            });
        }
    });
}
