//! The same latency samples recorded into OpenTelemetry histograms with
//! different units, boundaries, and value types, and the percentiles a
//! backend would reconstruct from each.
//!
//! Samples come from the pausing loopback server of chapter 2, measured with
//! an open-loop client: one set without pauses (sub-millisecond) and one with
//! a 200 ms pause every second.
//!
//! ```sh
//! cargo run --release -p otel-observability --bin histogram_buckets
//! ```

use std::error::Error;
use std::time::Duration;

use ch02_modeling::stall_server::{self, StallSchedule};
use latency_measure::{format_duration, percentile, sorted};
use opentelemetry::metrics::MeterProvider as _;
use opentelemetry_sdk::metrics::data::{AggregatedMetrics, MetricData, ResourceMetrics};
use opentelemetry_sdk::metrics::{
    Aggregation, InMemoryMetricExporter, Instrument, PeriodicReader, SdkMeterProvider, Stream,
};
use otel_observability::{SEMCONV_HTTP_DURATION_BOUNDARIES, quantile};

const QUANTILES: [(f64, &str); 3] = [(0.5, "p50"), (0.9, "p90"), (0.99, "p99")];

/// (metric name, what it shows, divisor that turns its value into seconds)
const SERIES: [(&str, &str, f64); 5] = [
    ("latency.s.default", "f64 seconds, SDK default buckets", 1.0),
    (
        "latency.s.semconv",
        "f64 seconds, semconv HTTP buckets",
        1.0,
    ),
    ("latency.ms.default", "f64 milliseconds, SDK default", 1e3),
    ("latency.s.u64", "u64 seconds, SDK default", 1.0),
    ("latency.s.exp", "f64 seconds, base-2 exponential", 1.0),
];

fn main() -> Result<(), Box<dyn Error>> {
    let service = Duration::from_micros(200);
    let sub_ms = {
        let addr = stall_server::spawn(
            StallSchedule {
                period: Duration::from_secs(1),
                stall: Duration::ZERO,
            },
            service,
        )?;
        stall_server::open_loop(addr, Duration::from_millis(1), 3_000)?.latencies
    };
    let paused = {
        let addr = stall_server::spawn(
            StallSchedule {
                period: Duration::from_secs(1),
                stall: Duration::from_millis(200),
            },
            service,
        )?;
        stall_server::open_loop(addr, Duration::from_millis(10), 500)?.latencies
    };
    report("no pauses, one request per ms", &sub_ms)?;
    report("200 ms pause every second, one request per 10 ms", &paused)?;
    Ok(())
}

fn report(label: &str, samples: &[Duration]) -> Result<(), Box<dyn Error>> {
    let raw = sorted(samples);
    let metrics = record_all(&raw)?;
    println!("== {label} (n={})", raw.len());
    print!("{:<36} {:>10}", "series", "max seen");
    for (_, name) in QUANTILES {
        print!(" {name:>10}");
    }
    println!();
    print!(
        "{:<36} {:>10}",
        "raw samples",
        format_duration(*raw.last().ok_or("empty")?)
    );
    for (q, _) in QUANTILES {
        print!(
            " {:>10}",
            format_duration(percentile(&raw, q).ok_or("empty")?)
        );
    }
    println!();
    for (name, description, divisor) in SERIES {
        let estimate = |q| estimate(&metrics, name, q).map(|v| seconds(v / divisor));
        let max = recorded_max(&metrics, name).map(|v| seconds(v / divisor));
        print!(
            "{description:<36} {:>10}",
            max.unwrap_or_else(|| "-".to_owned())
        );
        for (q, _) in QUANTILES {
            print!(" {:>10}", estimate(q).unwrap_or_else(|| "-".to_owned()));
        }
        println!();
    }
    println!();
    Ok(())
}

fn seconds(value: f64) -> String {
    Duration::try_from_secs_f64(value).map_or_else(|_| format!("{value}"), format_duration)
}

/// Records every sample into each series and returns the collected metrics.
fn record_all(samples: &[Duration]) -> Result<ResourceMetrics, Box<dyn Error>> {
    let exporter = InMemoryMetricExporter::default();
    let provider = SdkMeterProvider::builder()
        .with_reader(PeriodicReader::builder(exporter.clone()).build())
        .with_view(|instrument: &Instrument| {
            (instrument.name() == "latency.s.exp")
                .then(|| {
                    Stream::builder()
                        .with_aggregation(Aggregation::Base2ExponentialHistogram {
                            max_size: 160,
                            max_scale: 20,
                            record_min_max: true,
                        })
                        .build()
                        .ok()
                })
                .flatten()
        })
        .build();
    let meter = provider.meter("latency");
    let s_default = meter
        .f64_histogram("latency.s.default")
        .with_unit("s")
        .build();
    let s_semconv = meter
        .f64_histogram("latency.s.semconv")
        .with_unit("s")
        .with_boundaries(SEMCONV_HTTP_DURATION_BOUNDARIES.to_vec())
        .build();
    let ms_default = meter
        .f64_histogram("latency.ms.default")
        .with_unit("ms")
        .build();
    // The value type and unit the semantic-conventions crate's own example uses.
    let s_u64 = meter.u64_histogram("latency.s.u64").with_unit("s").build();
    let s_exp = meter.f64_histogram("latency.s.exp").with_unit("s").build();
    for sample in samples {
        s_default.record(sample.as_secs_f64(), &[]);
        s_semconv.record(sample.as_secs_f64(), &[]);
        ms_default.record(sample.as_secs_f64() * 1e3, &[]);
        s_u64.record(sample.as_secs(), &[]);
        s_exp.record(sample.as_secs_f64(), &[]);
    }
    provider.force_flush()?;
    let mut collected = exporter.get_finished_metrics()?;
    provider.shutdown()?;
    collected
        .pop()
        .ok_or_else(|| "no metrics were exported".into())
}

fn find<'a>(metrics: &'a ResourceMetrics, name: &str) -> Option<&'a AggregatedMetrics> {
    metrics
        .scope_metrics()
        .flat_map(|scope| scope.metrics())
        .find(|metric| metric.name() == name)
        .map(|metric| metric.data())
}

fn estimate(metrics: &ResourceMetrics, name: &str, q: f64) -> Option<f64> {
    match find(metrics, name)? {
        AggregatedMetrics::F64(MetricData::Histogram(histogram)) => {
            let point = histogram.data_points().next()?;
            let bounds: Vec<f64> = point.bounds().collect();
            let counts: Vec<u64> = point.bucket_counts().collect();
            quantile::explicit(&bounds, &counts, q)
        }
        AggregatedMetrics::U64(MetricData::Histogram(histogram)) => {
            let point = histogram.data_points().next()?;
            let bounds: Vec<f64> = point.bounds().collect();
            let counts: Vec<u64> = point.bucket_counts().collect();
            quantile::explicit(&bounds, &counts, q)
        }
        AggregatedMetrics::F64(MetricData::ExponentialHistogram(histogram)) => {
            let point = histogram.data_points().next()?;
            let bucket = point.positive_bucket();
            let counts: Vec<u64> = bucket.counts().collect();
            quantile::exponential(
                point.scale(),
                point.zero_count(),
                bucket.offset(),
                &counts,
                q,
            )
        }
        _ => None,
    }
}

fn recorded_max(metrics: &ResourceMetrics, name: &str) -> Option<f64> {
    match find(metrics, name)? {
        AggregatedMetrics::F64(MetricData::Histogram(h)) => h.data_points().next()?.max(),
        AggregatedMetrics::U64(MetricData::Histogram(h)) => {
            h.data_points().next()?.max().map(|v| v as f64)
        }
        AggregatedMetrics::F64(MetricData::ExponentialHistogram(h)) => {
            h.data_points().next()?.max()
        }
        _ => None,
    }
}
