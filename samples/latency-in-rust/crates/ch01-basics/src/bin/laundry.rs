//! Prints the laundry timelines of figures 1.2 and 1.3, plus a washer that never waits.
//!
//! ```sh
//! cargo run -p ch01-basics --bin laundry -- --wash 30 --dry 60 --loads 5
//! ```

use std::error::Error;

use ch01_basics::laundry::{Schedule, completion_interval, simulate};
use latency_measure::flag;

fn main() -> Result<(), Box<dyn Error>> {
    let wash: u32 = flag("wash", 30)?;
    let dry: u32 = flag("dry", 60)?;
    let loads: usize = flag("loads", 5)?;

    for schedule in Schedule::ALL {
        let timeline = simulate(schedule, wash, dry, loads);
        println!("== {} (W={wash} min, D={dry} min)", schedule.name());
        println!(
            "{:>4} {:>10} {:>9} {:>6} {:>8}",
            "load", "wash start", "dry start", "done", "latency"
        );
        for (index, load) in timeline.iter().enumerate() {
            println!(
                "{:>4} {:>10} {:>9} {:>6} {:>8}",
                index + 1,
                load.wash_start,
                load.dry_start,
                load.done,
                load.latency()
            );
        }
        if let Some(interval) = completion_interval(&timeline) {
            println!(
                "steady throughput: 1 load / {interval} min = {:.2} loads/hour\n",
                60.0 / f64::from(interval)
            );
        }
    }
    Ok(())
}
