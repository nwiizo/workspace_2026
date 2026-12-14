//! Opt-in replay against the local OTLP collector. No application credentials are exported.
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::{Result, enable_traces};
use opentelemetry::Context;
use opentelemetry::logs::{LogRecord, Logger, LoggerProvider, Severity};
use opentelemetry::metrics::{Meter, MeterProvider};
use opentelemetry::trace::{TraceContextExt, TracerProvider};
use opentelemetry_otlp::{LogExporter, MetricExporter, SpanExporter, WithExportConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::logs::{SdkLogger, SdkLoggerProvider};
use opentelemetry_sdk::metrics::{PeriodicReader, SdkMeterProvider};
use opentelemetry_sdk::trace::{SdkTracer, SdkTracerProvider};

mod bursts;

const SERVICE: &str = "mysql-pool-lab";

pub(super) fn observe<F: Future<Output = Result>>(
    replay: impl FnOnce(SdkTracer, Meter, SdkLogger) -> F,
) -> Result {
    enable_traces();
    let port: u16 = std::env::var("POOL_OTLP_PORT")?.parse()?;
    let base = format!("http://127.0.0.1:{port}/v1");
    let resource = Resource::builder().with_service_name(SERVICE).build();
    let traces = SdkTracerProvider::builder()
        .with_resource(resource.clone())
        .with_batch_exporter(
            SpanExporter::builder()
                .with_http()
                .with_endpoint(format!("{base}/traces"))
                .build()?,
        )
        .build();
    let logs = SdkLoggerProvider::builder()
        .with_resource(resource.clone())
        .with_batch_exporter(
            LogExporter::builder()
                .with_http()
                .with_endpoint(format!("{base}/logs"))
                .build()?,
        )
        .build();
    let exporter = MetricExporter::builder()
        .with_http()
        .with_endpoint(format!("{base}/metrics"))
        .build()?;
    let metrics = SdkMeterProvider::builder()
        .with_resource(resource)
        .with_reader(
            PeriodicReader::builder(exporter)
                .with_interval(Duration::from_millis(400))
                .build(),
        )
        .build();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let start = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    let result = runtime.block_on(replay(
        traces.tracer(SERVICE),
        metrics.meter(SERVICE),
        logs.logger(SERVICE),
    ));
    let end = SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis();
    traces.shutdown()?;
    metrics.shutdown()?;
    logs.shutdown()?;
    println!("from={start} to={end}");
    result
}

pub(super) fn event(logger: &SdkLogger, context: &Context, message: String) {
    let mut record = logger.create_log_record();
    record.set_body(message.into());
    record.set_severity_number(Severity::Info);
    let current = context.span();
    let span = current.span_context();
    record.set_trace_context(span.trace_id(), span.span_id(), Some(span.trace_flags()));
    logger.emit(record);
}
