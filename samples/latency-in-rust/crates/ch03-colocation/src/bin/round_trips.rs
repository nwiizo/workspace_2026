//! Round trips versus bandwidth (section 1.5, and WPE chapter 7): fetching
//! many small resources one after another, in parallel, or bundled.
//!
//! ```sh
//! cargo run --release -p ch03-colocation --bin round_trips
//! ```

use std::error::Error;

use ch03_colocation::link::{Fetch, Link, fetch, predicted, spawn_server};
use latency_measure::format_duration;

/// (label, link, resources, bytes each)
const SCENARIOS: [(&str, u64, f64, u32, usize); 4] = [
    ("long RTT, fast link", 100, 10.0, 20, 10_000),
    ("long RTT, 10x bandwidth", 100, 100.0, 20, 10_000),
    ("short RTT, slow link", 1, 1.0, 20, 25_000),
    ("short RTT, 10x bandwidth", 1, 10.0, 20, 25_000),
];

fn main() -> Result<(), Box<dyn Error>> {
    println!(
        "{:<26} {:>6} {:>8} {:<11} {:>10} {:>10}",
        "scenario", "RTT", "Mbit/s", "fetch", "predicted", "measured"
    );
    for (label, rtt_ms, megabits, count, size) in SCENARIOS {
        let link = Link::megabits(rtt_ms, megabits);
        let addr = spawn_server(link)?;
        for mode in Fetch::ALL {
            let measured = fetch(addr, mode, count, size)?;
            println!(
                "{label:<26} {:>6} {megabits:>8} {:<11} {:>10} {:>10}",
                format!("{rtt_ms}ms"),
                format!("{mode:?}"),
                format_duration(predicted(link, mode, count, size)),
                format_duration(measured),
            );
        }
    }
    Ok(())
}
