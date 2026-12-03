//! What OpenTelemetry's aggregation, sampling, and span processing do to the
//! latency you end up looking at.
//!
//! - [`quantile`]: percentile estimates from explicit-bucket and base-2
//!   exponential histograms, the way a backend reconstructs them.
//! - [`exporter`]: a span exporter with a configurable delay that counts what
//!   it receives, to observe export cost and dropped spans.

pub mod exporter;
pub mod quantile;

/// Boundaries the Rust SDK 0.33 uses for a histogram without an explicit view
/// or advisory boundaries (`default_aggregation_selector` in `pipeline.rs`).
pub const SDK_DEFAULT_BOUNDARIES: [f64; 15] = [
    0.0, 5.0, 10.0, 25.0, 50.0, 75.0, 100.0, 250.0, 500.0, 750.0, 1000.0, 2500.0, 5000.0, 7500.0,
    10000.0,
];

/// Advisory boundaries, in seconds, that the HTTP semantic conventions give
/// for `http.server.request.duration`.
pub const SEMCONV_HTTP_DURATION_BOUNDARIES: [f64; 14] = [
    0.005, 0.01, 0.025, 0.05, 0.075, 0.1, 0.25, 0.5, 0.75, 1.0, 2.5, 5.0, 7.5, 10.0,
];
