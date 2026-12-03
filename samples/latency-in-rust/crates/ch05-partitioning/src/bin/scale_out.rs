//! One node versus five (section 5.6): when does spreading requests across
//! nodes lower the tail?
//!
//! Each node is a server that answers one request at a time with 1 ms of CPU
//! work. An open-loop client spreads requests round robin, one connection per
//! node. Requests are sent either at fixed intervals, as the book's benchmark
//! does (every 10 ms), or with exponential gaps (Poisson arrivals) at the same
//! mean rate.
//!
//! ```sh
//! cargo run --release -p ch05-partitioning --bin scale_out
//! ```

use std::error::Error;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use ch02_modeling::stall_server::{self, StallSchedule};
use latency_measure::{Summary, format_duration, sleep_until};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

const SERVICE: Duration = Duration::from_millis(1);

#[derive(Debug, Clone, Copy)]
enum Arrivals {
    Fixed,
    Poisson,
}

fn main() -> Result<(), Box<dyn Error>> {
    println!("each node serves one request at a time, 1 ms each; open loop, round robin");
    println!(
        "{:<9} {:<10} {:>6} {:>10} {:>10} {:>10} {:>10}",
        "arrivals", "rate", "nodes", "load/node", "p50", "p99", "max"
    );
    for arrivals in [Arrivals::Fixed, Arrivals::Poisson] {
        for rate in [100.0, 800.0, 3_000.0] {
            for nodes in [1usize, 5] {
                let addrs = (0..nodes)
                    .map(|_| {
                        stall_server::spawn(
                            StallSchedule {
                                period: Duration::from_secs(1),
                                stall: Duration::ZERO,
                            },
                            SERVICE,
                        )
                    })
                    .collect::<Result<Vec<_>, _>>()?;
                let count = ((rate * 2.0) as usize).clamp(200, 3_000);
                let schedule = Arc::new(schedule(arrivals, rate, count));
                let latencies = round_robin(&addrs, schedule)?;
                let summary = Summary::from_samples(&latencies).ok_or("no samples")?;
                println!(
                    "{:<9} {:<10} {nodes:>6} {:>9.0}% {:>10} {:>10} {:>10}",
                    format!("{arrivals:?}"),
                    format!("{rate}/s"),
                    rate * SERVICE.as_secs_f64() / nodes as f64 * 100.0,
                    format_duration(summary.p50),
                    format_duration(summary.p99),
                    format_duration(summary.max),
                );
            }
        }
    }
    Ok(())
}

/// Intended send times for `count` requests at a mean of `rate` per second.
fn schedule(arrivals: Arrivals, rate: f64, count: usize) -> Vec<Instant> {
    let mut rng = StdRng::seed_from_u64(rate.to_bits());
    let mut at = Instant::now() + Duration::from_millis(5);
    (0..count)
        .map(|_| {
            let gap = match arrivals {
                Arrivals::Fixed => 1.0 / rate,
                Arrivals::Poisson => -(1.0 - rng.random::<f64>()).ln() / rate,
            };
            let now = at;
            at += Duration::from_secs_f64(gap);
            now
        })
        .collect()
}

/// Sends request `i` at `schedule[i]` to node `i % n` and returns latencies
/// measured from the intended send times.
fn round_robin(
    addrs: &[SocketAddr],
    schedule: Arc<Vec<Instant>>,
) -> Result<Vec<Duration>, Box<dyn Error>> {
    let count = schedule.len();
    let (sender, receiver) = mpsc::channel();
    let mut writers = Vec::new();
    for (node, addr) in addrs.iter().enumerate() {
        let stream = TcpStream::connect(addr)?;
        stream.set_nodelay(true)?;
        let mut reader = stream.try_clone()?;
        let sender = sender.clone();
        let schedule = Arc::clone(&schedule);
        let expected = (node..count).step_by(addrs.len()).count();
        thread::spawn(move || {
            let mut reply = [0u8; 8];
            for _ in 0..expected {
                if reader.read_exact(&mut reply).is_err() {
                    break;
                }
                let seq = u64::from_le_bytes(reply) as usize;
                let _ = sender.send(Instant::now().saturating_duration_since(schedule[seq]));
            }
        });
        writers.push(stream);
    }
    drop(sender);
    for (seq, &at) in schedule.iter().enumerate() {
        sleep_until(at);
        let node = seq % writers.len();
        writers[node].write_all(&(seq as u64).to_le_bytes())?;
    }
    Ok(receiver.iter().take(count).collect())
}
