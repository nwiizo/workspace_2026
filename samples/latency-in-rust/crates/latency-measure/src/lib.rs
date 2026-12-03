//! Helpers shared by the chapter experiments.
//!
//! Every experiment reports latency as a distribution. Percentiles use the
//! nearest-rank method on raw samples, so a reported p99 is a latency that a
//! request actually observed rather than an interpolated value.
//!
//! ```
//! use std::time::Duration;
//! use latency_measure::Summary;
//!
//! let samples: Vec<Duration> = (1..=100).map(Duration::from_millis).collect();
//! let summary = Summary::from_samples(&samples).expect("samples are not empty");
//! assert_eq!(summary.p50, Duration::from_millis(50));
//! assert_eq!(summary.p99, Duration::from_millis(99));
//! assert_eq!(summary.max, Duration::from_millis(100));
//! ```

mod args;
mod csv;
mod pace;
mod qos;
mod render;
mod summary;

pub use args::{ArgError, flag};
pub use csv::{CsvError, read_latency_csv, write_latency_csv};
pub use pace::{clock_resolution, sleep_until};
pub use qos::{Qos, set_current_thread_qos};
pub use render::{format_duration, render_ecdf, render_histogram, render_report};
pub use summary::{Summary, fraction_at_or_below, percentile, sorted};
