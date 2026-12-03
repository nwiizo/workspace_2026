//! Sends traces, metrics, and logs over OTLP/HTTP to a local Collector, so the
//! same requests can be inspected in Jaeger, Prometheus, and Loki.
//!
//! Each request is a root span `GET /orders` with three sequential child spans
//! `db.query`. 1% of requests have one query that takes about 1 s. Span times
//! are set explicitly; the durations are also recorded into three histograms
//! (SDK default buckets, semconv buckets, base-2 exponential), and a warning
//! log linked to the trace is emitted for each slow request.
//!
//! ```sh
//! # with a Collector listening on 127.0.0.1:4318
//! cargo run --release -p otel-observability --bin otlp_demo -- --requests 5000
//! ```

use std::error::Error;
use std::time::{Duration, SystemTime};

use latency_measure::{Summary, flag, format_duration};
use opentelemetry::logs::{LogRecord, Logger, LoggerProvider, Severity};
use opentelemetry::metrics::MeterProvider as _;
use opentelemetry::trace::{Span, TraceContextExt, Tracer, TracerProvider};
use opentelemetry::{Context, KeyValue};
use opentelemetry_otlp::{LogExporter, MetricExporter, SpanExporter, WithExportConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::SdkLoggerProvider;
use opentelemetry_sdk::metrics::{
    Aggregation, Instrument, PeriodicReader, SdkMeterProvider, Stream,
};
use opentelemetry_sdk::trace::{
    BatchConfigBuilder, BatchSpanProcessor, Sampler, SdkTracerProvider,
};
use otel_observability::SEMCONV_HTTP_DURATION_BOUNDARIES;
use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};

const SERVICE: &str = "orders-demo";

fn main() -> Result<(), Box<dyn Error>> {
    let requests: usize = flag("requests", 5_000)?;
    let base: String = flag("endpoint", String::from("http://127.0.0.1:4318"))?;
    let service: String = flag("service", String::from(SERVICE))?;
    // Fraction of traces the SDK keeps before anything leaves the process.
    let head_ratio: f64 = flag("head-ratio", 1.0)?;
    let resource = Resource::builder().with_service_name(service).build();

    // Queue sized for the whole run so the SDK itself drops nothing.
    let spans = SpanExporter::builder()
        .with_http()
        .with_endpoint(format!("{base}/v1/traces"))
        .build()?;
    let tracer_provider = SdkTracerProvider::builder()
        .with_resource(resource.clone())
        .with_sampler(Sampler::ParentBased(Box::new(Sampler::TraceIdRatioBased(
            head_ratio,
        ))))
        .with_span_processor(
            BatchSpanProcessor::builder(spans)
                .with_batch_config(
                    BatchConfigBuilder::default()
                        .with_max_queue_size(requests * 4 + 1_024)
                        .build(),
                )
                .build(),
        )
        .build();
    let metrics = MetricExporter::builder()
        .with_http()
        .with_endpoint(format!("{base}/v1/metrics"))
        .build()?;
    let meter_provider = SdkMeterProvider::builder()
        .with_resource(resource.clone())
        .with_reader(PeriodicReader::builder(metrics).build())
        .with_view(|instrument: &Instrument| {
            (instrument.name() == "demo.request.duration.exp")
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
    let logs = LogExporter::builder()
        .with_http()
        .with_endpoint(format!("{base}/v1/logs"))
        .build()?;
    let logger_provider = SdkLoggerProvider::builder()
        .with_resource(resource)
        .with_batch_exporter(logs)
        .build();

    let tracer = tracer_provider.tracer("otlp_demo");
    let meter = meter_provider.meter("otlp_demo");
    let logger = logger_provider.logger("otlp_demo");
    let default_buckets = meter
        .f64_histogram("demo.request.duration.default")
        .with_unit("s")
        .build();
    let semconv_buckets = meter
        .f64_histogram("demo.request.duration.semconv")
        .with_unit("s")
        .with_boundaries(SEMCONV_HTTP_DURATION_BOUNDARIES.to_vec())
        .build();
    let exponential = meter
        .f64_histogram("demo.request.duration.exp")
        .with_unit("s")
        .build();

    let mut rng = StdRng::seed_from_u64(42);
    let mut durations = Vec::with_capacity(requests);
    let mut slow = 0;
    // Requests start 1 ms apart, ending just before now.
    let origin = SystemTime::now() - Duration::from_millis(requests as u64 + 2_000);
    for index in 0..requests {
        let start = origin + Duration::from_millis(index as u64);
        let is_slow = rng.random::<f64>() < 0.01;
        let slow_query = rng.random_range(0..3);
        let mut root = tracer
            .span_builder("GET /orders")
            .with_start_time(start)
            .start(&tracer);
        let parent = Context::current().with_remote_span_context(root.span_context().clone());
        let mut at = start + Duration::from_micros(rng.random_range(200..500));
        for query in 0..3 {
            let took = if is_slow && query == slow_query {
                Duration::from_millis(rng.random_range(900..1_100))
            } else {
                Duration::from_micros(rng.random_range(2_000..3_500))
            };
            let mut child = tracer
                .span_builder("db.query")
                .with_start_time(at)
                .with_attributes([KeyValue::new("db.query.index", query)])
                .start_with_context(&tracer, &parent);
            at += took;
            child.end_with_timestamp(at);
        }
        let end = at + Duration::from_micros(rng.random_range(100..300));
        let duration = end.duration_since(start).unwrap_or_default();
        root.end_with_timestamp(end);
        durations.push(duration);

        let attributes = [KeyValue::new("http.route", "/orders")];
        default_buckets.record(duration.as_secs_f64(), &attributes);
        semconv_buckets.record(duration.as_secs_f64(), &attributes);
        exponential.record(duration.as_secs_f64(), &attributes);

        if duration > Duration::from_millis(500) {
            slow += 1;
            let context = root.span_context();
            let mut record = logger.create_log_record();
            record.set_severity_number(Severity::Warn);
            record.set_severity_text("WARN");
            record.set_body(format!("slow request: {} ms", duration.as_millis()).into());
            record.add_attribute("http.route", "/orders");
            record.set_trace_context(
                context.trace_id(),
                context.span_id(),
                Some(context.trace_flags()),
            );
            logger.emit(record);
        }
    }

    tracer_provider.force_flush()?;
    meter_provider.force_flush()?;
    logger_provider.force_flush()?;
    tracer_provider.shutdown()?;
    meter_provider.shutdown()?;
    logger_provider.shutdown()?;

    let truth = Summary::from_samples(&durations).ok_or("no requests")?;
    println!(
        "sent {requests} traces ({} spans), {slow} slow requests, {slow} warning logs",
        requests * 4
    );
    println!(
        "true request duration: p50={} p90={} p99={} max={}",
        format_duration(truth.p50),
        format_duration(truth.p90),
        format_duration(truth.p99),
        format_duration(truth.max)
    );
    Ok(())
}
