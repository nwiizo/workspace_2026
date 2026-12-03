//! Same paused share, shorter pauses: what a closed-loop and an open-loop
//! client each report when one long pause is split into several short ones.
//!
//! The server stays paused 20% of the time in every row. A browser main
//! thread behaves the same way when it runs long tasks: input that arrives
//! during a task waits for the rest of it, which is why RAIL suggests working
//! in chunks of at most 50 ms and why INP grows with long tasks.
//!
//! ```sh
//! cargo run --release -p ch02-modeling --bin long_tasks
//! ```

use std::error::Error;
use std::time::Duration;

use ch02_modeling::stall_server::{self, StallSchedule};
use latency_measure::{Summary, flag, format_duration};

/// (period, pause) in milliseconds; every pair pauses 20% of the time.
const SHAPES: [(u64, u64); 4] = [(1_000, 200), (500, 100), (250, 50), (100, 20)];

fn main() -> Result<(), Box<dyn Error>> {
    let duration = Duration::from_millis(flag("duration-ms", 5_000)?);
    // 3 ms divides none of the periods, so send times drift across each pause
    // instead of always landing at the same offsets.
    let interval = Duration::from_millis(flag("interval-ms", 3)?);
    let service = Duration::from_micros(flag("service-us", 200)?);
    let count = u32::try_from(duration.as_nanos() / interval.as_nanos().max(1))?;

    println!(
        "{} per client, open loop every {}, service {}",
        format_duration(duration),
        format_duration(interval),
        format_duration(service)
    );
    println!(
        "{:>14} {:>12} {:>10} {:>10} {:>10} {:>10} {:>10}",
        "pause/period", "closed p99", "open p50", "open p75", "open p90", "open p99", "open max"
    );
    for (period, pause) in SHAPES {
        let schedule = StallSchedule {
            period: Duration::from_millis(period),
            stall: Duration::from_millis(pause),
        };
        let addr = stall_server::spawn(schedule, service)?;
        let closed = Summary::from_samples(&stall_server::closed_loop(addr, duration)?)
            .ok_or("closed loop recorded no samples")?;
        let open_run = stall_server::open_loop(addr, interval, count)?;
        let open = latency_measure::sorted(&open_run.latencies);
        let open_summary = Summary::from_sorted(&open).ok_or("open loop recorded no samples")?;
        let p75 = latency_measure::percentile(&open, 0.75).ok_or("no p75")?;
        println!(
            "{:>14} {:>12} {:>10} {:>10} {:>10} {:>10} {:>10}",
            format!("{pause}/{period} ms"),
            format_duration(closed.p99),
            format_duration(open_summary.p50),
            format_duration(p75),
            format_duration(open_summary.p90),
            format_duration(open_summary.p99),
            format_duration(open_summary.max),
        );
        let lag = Summary::from_samples(&open_run.send_lags).ok_or("no send lags")?;
        if lag.p99 > Duration::from_millis(1) {
            println!(
                "{:>14} warning: generator lag p99 {} is part of the open-loop latency",
                "",
                format_duration(lag.p99)
            );
        }
    }
    Ok(())
}
