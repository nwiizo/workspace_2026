//! Write latency and read-your-writes under asynchronous, majority, and
//! synchronous replication (sections 4.4.4, 4.5, 4.7).
//!
//! One primary and four replicas on loopback. Replica round trips stand in
//! for placement: same zone 1 ms, another zone 3 ms, another region 20 ms,
//! another continent 80 ms (assumed values, not measurements). Each replica
//! stalls 50 ms on 1% of writes, as an fsync or GC pause might.
//!
//! ```sh
//! cargo run --release -p ch04-replication --bin replication
//! ```

use std::error::Error;
use std::time::{Duration, Instant};

use ch04_replication::kv::{Ack, Primary, Replica, ReplicaProfile, spawn_replica};
use latency_measure::{Summary, flag, format_duration};

const RTTS_MS: [u64; 4] = [1, 3, 20, 80];

fn main() -> Result<(), Box<dyn Error>> {
    let writes: u64 = flag("writes", 400)?;
    println!("replica RTTs {RTTS_MS:?} ms, 1% of writes stall 50 ms at each replica");
    println!(
        "{:<10} {:>6} {:>9} {:>9} {:>9}   stale reads right after the ack, per replica",
        "ack", "writes", "p50", "p99", "max"
    );
    for (ack, count) in [
        (Ack::None, writes),
        (Ack::Majority, writes),
        (Ack::All, writes / 4),
    ] {
        let base = Instant::now();
        let replicas: Vec<Replica> = RTTS_MS
            .iter()
            .enumerate()
            .map(|(i, &ms)| {
                spawn_replica(
                    ReplicaProfile {
                        rtt: Duration::from_millis(ms),
                        stall: (0.01, Duration::from_millis(50)),
                    },
                    base,
                    i as u64 + 1,
                )
            })
            .collect::<Result<_, _>>()?;
        let refs: Vec<&Replica> = replicas.iter().collect();
        let primary = Primary::connect(&refs, base)?;

        let mut latencies = Vec::new();
        let mut stale = [0u64; RTTS_MS.len()];
        for key in 1..=count {
            let started = Instant::now();
            primary.put(key, key, ack)?;
            latencies.push(started.elapsed());
            for (i, replica) in replicas.iter().enumerate() {
                if replica.read(key) != Some(key) {
                    stale[i] += 1;
                }
            }
        }
        let summary = Summary::from_samples(&latencies).ok_or("no writes")?;
        let shares: Vec<String> = stale
            .iter()
            .zip(RTTS_MS)
            .map(|(&n, ms)| format!("{ms}ms:{:.0}%", n as f64 / count as f64 * 100.0))
            .collect();
        println!(
            "{:<10} {count:>6} {:>9} {:>9} {:>9}   {}",
            format!("{ack:?}"),
            format_duration(summary.p50),
            format_duration(summary.p99),
            format_duration(summary.max),
            shares.join("  ")
        );
    }
    Ok(())
}
