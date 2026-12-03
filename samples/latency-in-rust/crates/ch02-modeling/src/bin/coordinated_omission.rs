//! Coordinated omission (section 2.5): the same pausing server measured by a
//! closed-loop client, an open-loop client, HdrHistogram's correction of the
//! closed-loop samples, and an open-loop run that drops timeouts.
//!
//! ```sh
//! cargo run --release -p ch02-modeling --bin coordinated_omission
//! ```

use std::error::Error;
use std::time::Duration;

use ch02_modeling::stall_server::{self, StallSchedule};
use hdrhistogram::Histogram;
use latency_measure::{Summary, flag, format_duration, percentile, sorted};

/// p50, p90, p99, p99.9, and max, the columns of the comparison table.
const QUANTILES: [f64; 5] = [0.5, 0.9, 0.99, 0.999, 1.0];

fn main() -> Result<(), Box<dyn Error>> {
    let duration = Duration::from_millis(flag("duration-ms", 5_000)?);
    let interval = Duration::from_millis(flag("interval-ms", 10)?);
    let schedule = StallSchedule {
        period: Duration::from_millis(flag("period-ms", 1_000)?),
        stall: Duration::from_millis(flag("stall-ms", 200)?),
    };
    let service = Duration::from_micros(flag("service-us", 200)?);
    let timeout = Duration::from_millis(flag("timeout-ms", 100)?);

    println!(
        "server: service {} per request, paused {} of every {} ({:.0}% of the time)",
        format_duration(service),
        format_duration(schedule.stall),
        format_duration(schedule.period),
        schedule.paused_fraction() * 100.0
    );
    let addr = stall_server::spawn(schedule, service)?;

    let closed = sorted(&stall_server::closed_loop(addr, duration)?);
    let count = u32::try_from(duration.as_nanos() / interval.as_nanos().max(1))?;
    let open_run = stall_server::open_loop(addr, interval, count)?;
    let open = sorted(&open_run.latencies);
    let send_lags = sorted(&open_run.send_lags);

    let closed_median = Summary::from_sorted(&closed)
        .ok_or("closed loop recorded no samples")?
        .p50;
    let corrected = corrected_histogram(&closed, closed_median)?;
    let censored: Vec<Duration> = open.iter().copied().filter(|&l| l <= timeout).collect();

    println!(
        "closed loop: {duration:?}; open loop: one request every {}; correction interval = closed-loop p50 {}\n",
        format_duration(interval),
        format_duration(closed_median),
    );
    println!(
        "{:<28} {:>9} {:>9} {:>9} {:>9} {:>9} {:>7}",
        "measurement", "p50", "p90", "p99", "p99.9", "max", "n"
    );
    print_row("closed loop (raw)", &closed);
    print_corrected_row("closed loop + record_correct", &corrected);
    print_row("open loop", &open);
    print_row(
        &format!("open loop, drop > {}", format_duration(timeout)),
        &censored,
    );
    print_row("open loop: generator lag", &send_lags);
    println!(
        "\nopen-loop requests over {}: {} of {} were dropped",
        format_duration(timeout),
        open.len() - censored.len(),
        open.len()
    );
    Ok(())
}

fn print_row(label: &str, sorted: &[Duration]) {
    print!("{label:<28}");
    for quantile in QUANTILES {
        let value = percentile(sorted, quantile).map_or_else(|| "-".to_owned(), format_duration);
        print!(" {value:>9}");
    }
    println!(" {:>7}", sorted.len());
}

fn print_corrected_row(label: &str, histogram: &Histogram<u64>) {
    print!("{label:<28}");
    for quantile in QUANTILES {
        let micros = histogram.value_at_quantile(quantile);
        print!(" {:>9}", format_duration(Duration::from_micros(micros)));
    }
    println!(" {:>7}", histogram.len());
}

/// Closed-loop samples re-recorded with HdrHistogram's coordinated-omission
/// correction: a sample longer than `expected` also records the requests
/// that would have been sent every `expected` during it.
fn corrected_histogram(
    samples: &[Duration],
    expected: Duration,
) -> Result<Histogram<u64>, Box<dyn Error>> {
    let mut histogram = Histogram::<u64>::new_with_bounds(1, 60_000_000, 3)?;
    let expected_micros = u64::try_from(expected.as_micros())?.max(1);
    for sample in samples {
        let micros = u64::try_from(sample.as_micros())?.max(1);
        histogram.record_correct(micros, expected_micros)?;
    }
    Ok(histogram)
}
