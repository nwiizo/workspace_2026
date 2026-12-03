//! Core-to-core round trips inside one machine (section 3.1).
//!
//! Two threads bounce a counter through a pair of atomics, each spinning on
//! the other's write. A round trip is two cache-line transfers between the
//! cores running the threads. macOS cannot pin threads, so the QoS class is
//! used to steer one thread toward the efficiency cores.
//!
//! ```sh
//! cargo run --release -p ch03-colocation --bin core_pingpong
//! ```

use std::error::Error;
use std::hint::spin_loop;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Instant;

use latency_measure::{Qos, flag, set_current_thread_qos};

/// Keeps the two atomics on separate 128-byte cache lines.
#[repr(align(128))]
struct Padded(AtomicU64);

fn main() -> Result<(), Box<dyn Error>> {
    let rounds: u64 = flag("rounds", 2_000_000)?;
    let repeats: usize = flag("repeats", 5)?;
    println!("{rounds} round trips per run, median of {repeats} runs");
    println!(
        "{:<34} {:>14}",
        "threads (ping / pong)", "ns per round trip"
    );
    for (label, ping, pong) in [
        (
            "user-interactive / user-interactive",
            Qos::UserInteractive,
            Qos::UserInteractive,
        ),
        (
            "user-interactive / background",
            Qos::UserInteractive,
            Qos::Background,
        ),
        ("background / background", Qos::Background, Qos::Background),
    ] {
        let mut runs: Vec<f64> = (0..repeats.max(1))
            .map(|_| round_trip_nanos(rounds, ping, pong))
            .collect::<Result<_, _>>()?;
        runs.sort_by(f64::total_cmp);
        println!("{label:<34} {:>14.1}", runs[runs.len() / 2]);
    }
    Ok(())
}

fn round_trip_nanos(rounds: u64, ping_qos: Qos, pong_qos: Qos) -> Result<f64, Box<dyn Error>> {
    // Set the measuring thread's class before the responder starts spinning,
    // so an error here cannot leave the responder waiting forever.
    set_current_thread_qos(ping_qos)?;
    let ping = Padded(AtomicU64::new(0));
    let pong = Padded(AtomicU64::new(0));
    thread::scope(|scope| {
        let responder = scope.spawn(|| {
            // A refused class only changes placement, so measure anyway.
            if let Err(error) = set_current_thread_qos(pong_qos) {
                eprintln!("warning: could not set {pong_qos:?} on the responder: {error}");
            }
            for round in 1..=rounds {
                while ping.0.load(Ordering::Acquire) != round {
                    spin_loop();
                }
                pong.0.store(round, Ordering::Release);
            }
        });
        let started = Instant::now();
        for round in 1..=rounds {
            ping.0.store(round, Ordering::Release);
            while pong.0.load(Ordering::Acquire) != round {
                spin_loop();
            }
        }
        let elapsed = started.elapsed();
        responder.join().map_err(|_| "responder thread panicked")?;
        Ok(elapsed.as_nanos() as f64 / rounds as f64)
    })
}
