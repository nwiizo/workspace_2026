//! What a span costs the request that creates it (Latency 10.7: instrumentation
//! can ruin the latency it measures).
//!
//! `SimpleSpanProcessor` exports on the thread that ends the span, under a
//! mutex; `BatchSpanProcessor` hands the span to a background thread. The
//! exporter here waits a fixed time per export to stand in for a network call.
//!
//! ```sh
//! cargo run --release -p otel-observability --bin overhead
//! ```

use std::error::Error;
use std::hint::black_box;
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

use latency_measure::{Summary, format_duration};
use opentelemetry::global::BoxedTracer;
use opentelemetry::metrics::MeterProvider as _;
use opentelemetry::trace::{Tracer, TracerProvider};
use opentelemetry_sdk::metrics::{InMemoryMetricExporter, PeriodicReader, SdkMeterProvider};
use opentelemetry_sdk::trace::{Sampler, SdkTracerProvider};
use otel_observability::exporter::CountingExporter;

fn main() -> Result<(), Box<dyn Error>> {
    println!("cost of tracer.in_span(\"request\", |_| {{}}) on the calling thread");
    println!(
        "{:<44} {:>8} {:>10} {:>10} {:>10}",
        "configuration", "spans", "p50", "p99", "exported"
    );

    // No provider installed: the global tracer is a no-op.
    let noop = opentelemetry::global::tracer("noop");
    row_boxed("no SDK (global no-op tracer)", &noop, 200_000);

    for (label, sampler, batch, delay, spans) in [
        (
            "SDK, AlwaysOff, batch",
            Sampler::AlwaysOff,
            true,
            Duration::ZERO,
            200_000,
        ),
        (
            "SDK, AlwaysOn, batch, export 0 ms",
            Sampler::AlwaysOn,
            true,
            Duration::ZERO,
            200_000,
        ),
        (
            "SDK, AlwaysOn, batch, export 1 ms/batch",
            Sampler::AlwaysOn,
            true,
            Duration::from_millis(1),
            200_000,
        ),
        (
            "SDK, AlwaysOn, simple, export 0 ms",
            Sampler::AlwaysOn,
            false,
            Duration::ZERO,
            200_000,
        ),
        (
            "SDK, AlwaysOn, simple, export 1 ms/span",
            Sampler::AlwaysOn,
            false,
            Duration::from_millis(1),
            500,
        ),
    ] {
        let exporter = CountingExporter::new(delay);
        let builder = SdkTracerProvider::builder().with_sampler(sampler);
        let provider = if batch {
            builder.with_batch_exporter(exporter.clone()).build()
        } else {
            builder.with_simple_exporter(exporter.clone()).build()
        };
        let tracer = provider.tracer("overhead");
        let latencies = time_spans(|| tracer.in_span("request", |_| {}), spans);
        provider.force_flush()?;
        print_row(label, &latencies, exporter.exported())?;
        provider.shutdown()?;
    }

    // Four request threads ending spans at once through the simple processor.
    let exporter = CountingExporter::new(Duration::from_millis(1));
    let provider = SdkTracerProvider::builder()
        .with_simple_exporter(exporter.clone())
        .build();
    let tracer = provider.tracer("overhead");
    let all = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..4 {
            scope.spawn(|| {
                let latencies = time_spans(|| tracer.in_span("request", |_| {}), 200);
                all.lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .extend(latencies);
            });
        }
    });
    let latencies = all.into_inner().unwrap_or_else(|p| p.into_inner());
    print_row(
        "4 threads, simple, export 1 ms/span",
        &latencies,
        exporter.exported(),
    )?;
    provider.shutdown()?;

    println!("\ncost of histogram.record(value) on the calling thread");
    let exporter = InMemoryMetricExporter::default();
    let meters = SdkMeterProvider::builder()
        .with_reader(PeriodicReader::builder(exporter).build())
        .build();
    let histogram = meters.meter("overhead").f64_histogram("latency").build();
    let latencies = time_spans(|| histogram.record(black_box(0.0042), &[]), 200_000);
    print_row("f64 histogram, default buckets", &latencies, 0)?;
    meters.shutdown()?;
    Ok(())
}

fn row_boxed(label: &str, tracer: &BoxedTracer, spans: usize) {
    let latencies = time_spans(|| tracer.in_span("request", |_| {}), spans);
    if let Some(summary) = Summary::from_samples(&latencies) {
        println!(
            "{label:<44} {spans:>8} {:>10} {:>10} {:>10}",
            format_duration(summary.p50),
            format_duration(summary.p99),
            "-"
        );
    }
}

/// Times `count` calls of `work` one by one.
fn time_spans(mut work: impl FnMut(), count: usize) -> Vec<Duration> {
    (0..count)
        .map(|_| {
            let started = Instant::now();
            work();
            started.elapsed()
        })
        .collect()
}

fn print_row(label: &str, latencies: &[Duration], exported: usize) -> Result<(), Box<dyn Error>> {
    let summary = Summary::from_samples(latencies).ok_or("no samples")?;
    println!(
        "{label:<44} {:>8} {:>10} {:>10} {:>10}",
        latencies.len(),
        format_duration(summary.p50),
        format_duration(summary.p99),
        exported
    );
    Ok(())
}
