//! Table 4.1: downtime allowed per day, month, and year.
//!
//! ```sh
//! cargo run -p ch04-replication --bin nines
//! ```

use ch04_replication::nines::downtime;
use latency_measure::format_duration;

fn main() {
    println!(
        "{:<14} {:>12} {:>12} {:>12}",
        "availability", "per day", "per month", "per year"
    );
    for nines in 1..=5 {
        let [day, month, year] = downtime(nines);
        let percent = 100.0 - 10f64.powi(2 - i32::try_from(nines).unwrap_or(0));
        println!(
            "{:<14} {:>12} {:>12} {:>12}",
            format!("{percent}%"),
            format_duration(day),
            format_duration(month),
            format_duration(year)
        );
    }
}
