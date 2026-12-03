//! What head sampling and tail sampling keep of a latency distribution.
//!
//! 100,000 request spans: 99% take 8-12 ms and 1% take about 1 s, the shape of
//! the "tail at scale" example in Latency 2.2. Spans are recorded through the
//! Rust SDK with explicit start and end times. Head sampling uses the SDK's
//! `TraceIdRatioBased(0.1)`. Tail sampling is emulated after the fact the way a
//! Collector tail-sampling policy would apply it: keep every span slower than
//! 500 ms, plus 10% of the rest chosen by trace ID.
//!
//! ```sh
//! cargo run --release -p otel-observability --bin sampling
//! ```

use std::error::Error;
use std::time::{Duration, SystemTime};

use latency_measure::{Summary, format_duration};
use opentelemetry::trace::{Span, Tracer, TracerProvider};
use opentelemetry_sdk::trace::{InMemorySpanExporter, Sampler, SdkTracerProvider, SpanData};
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

const REQUESTS: usize = 100_000;
const SLOW: Duration = Duration::from_millis(500);

fn main() -> Result<(), Box<dyn Error>> {
    let mut rng = StdRng::seed_from_u64(2013);
    let durations: Vec<Duration> = (0..REQUESTS)
        .map(|_| {
            let millis = if rng.random::<f64>() < 0.01 {
                rng.random_range(900.0..1_100.0)
            } else {
                rng.random_range(8.0..12.0)
            };
            Duration::from_secs_f64(millis / 1e3)
        })
        .collect();

    let everything = record(&durations, Sampler::AlwaysOn)?;
    let head = record(&durations, Sampler::TraceIdRatioBased(0.1))?;
    let tail: Vec<SpanData> = everything
        .iter()
        .filter(|span| span_duration(span) > SLOW || trace_id_fraction(span) < 0.1)
        .cloned()
        .collect();

    println!("{REQUESTS} requests, 1% around 1 s; percentiles computed from the kept spans");
    println!(
        "{:<34} {:>7} {:>10} {:>9} {:>9} {:>9}",
        "kept by", "spans", "slow kept", "p50", "p99", "p99.9"
    );
    let truth = Summary::from_samples(&durations).ok_or("no requests")?;
    print_row(
        "all requests (truth)",
        durations.len(),
        durations.iter().filter(|&&d| d > SLOW).count(),
        &truth,
    );
    for (label, spans) in [
        ("SDK AlwaysOn", &everything),
        ("SDK TraceIdRatioBased(0.1) (head)", &head),
        ("tail policy: slow + 10% of rest", &tail),
    ] {
        let kept: Vec<Duration> = spans.iter().map(span_duration).collect();
        let summary = Summary::from_samples(&kept).ok_or("nothing kept")?;
        let slow = kept.iter().filter(|&&d| d > SLOW).count();
        print_row(label, kept.len(), slow, &summary);
    }
    Ok(())
}

fn print_row(label: &str, spans: usize, slow: usize, summary: &Summary) {
    println!(
        "{label:<34} {spans:>7} {slow:>10} {:>9} {:>9} {:>9}",
        format_duration(summary.p50),
        format_duration(summary.p99),
        format_duration(summary.p999),
    );
}

/// Records one root span per request and returns the spans the sampler kept.
fn record(durations: &[Duration], sampler: Sampler) -> Result<Vec<SpanData>, Box<dyn Error>> {
    let exporter = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder()
        .with_sampler(sampler)
        .with_simple_exporter(exporter.clone())
        .build();
    let tracer = provider.tracer("sampling");
    let origin = SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_000);
    for (index, duration) in durations.iter().enumerate() {
        let start = origin + Duration::from_millis(index as u64);
        let mut span = tracer
            .span_builder("GET /orders")
            .with_start_time(start)
            .start(&tracer);
        span.end_with_timestamp(start + *duration);
    }
    let spans = exporter.get_finished_spans()?;
    provider.shutdown()?;
    Ok(spans)
}

fn span_duration(span: &SpanData) -> Duration {
    span.end_time
        .duration_since(span.start_time)
        .unwrap_or_default()
}

/// The low 64 bits of the trace ID as a fraction of the full range.
fn trace_id_fraction(span: &SpanData) -> f64 {
    let bytes = span.span_context.trace_id().to_bytes();
    let mut low = [0u8; 8];
    low.copy_from_slice(&bytes[8..]);
    u64::from_be_bytes(low) as f64 / u64::MAX as f64
}
