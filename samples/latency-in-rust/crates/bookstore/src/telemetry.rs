//! Step 1 (Latency 10.7): a trace of every request across the services.
//!
//! When `OTEL_EXPORTER_OTLP_ENDPOINT` is set (for example
//! `http://jaeger:4318`), each service exports spans over OTLP/HTTP: one
//! server span per request it answers, one client span per call to another
//! service, and one span per database statement. The W3C `traceparent`
//! header carries the trace from service to service. Without the variable
//! nothing is created or sent, so the other steps run without tracing.
//!
//! Every span is kept (no sampling), and the export queue is sized so that
//! none is dropped at the measured load.

use std::sync::OnceLock;
use std::time::Duration;

use axum::extract::{MatchedPath, Request};
use axum::http::{HeaderMap, HeaderName, HeaderValue};
use axum::middleware::Next;
use axum::response::Response;
use opentelemetry::propagation::{Extractor, Injector};
use opentelemetry::trace::{FutureExt, Span, SpanKind, TraceContextExt, Tracer};
use opentelemetry::{Context, KeyValue, global};
use opentelemetry_otlp::{SpanExporter, WithExportConfig};
use opentelemetry_sdk::Resource;
use opentelemetry_sdk::propagation::TraceContextPropagator;
use opentelemetry_sdk::trace::{BatchConfigBuilder, BatchSpanProcessor, SdkTracerProvider};

static ENABLED: OnceLock<bool> = OnceLock::new();

/// Whether this process exports spans.
pub fn enabled() -> bool {
    ENABLED.get().copied().unwrap_or(false)
}

#[derive(Debug, thiserror::Error)]
pub enum TelemetryError {
    #[error("OTLP exporter: {0}")]
    Exporter(#[from] opentelemetry_otlp::ExporterBuildError),
    #[error("starting telemetry: {0}")]
    Join(#[from] tokio::task::JoinError),
}

/// The tracer provider, flushed on [`Telemetry::stop`].
pub struct Telemetry(Option<SdkTracerProvider>);

impl Telemetry {
    /// Reads `OTEL_EXPORTER_OTLP_ENDPOINT` and, if set, starts exporting spans
    /// as `service` (or `OTEL_SERVICE_NAME`).
    pub async fn start(service: &'static str) -> Result<Self, TelemetryError> {
        let Ok(endpoint) = std::env::var("OTEL_EXPORTER_OTLP_ENDPOINT") else {
            let _ = ENABLED.set(false);
            return Ok(Self(None));
        };
        let name = std::env::var("OTEL_SERVICE_NAME").unwrap_or_else(|_| service.to_owned());
        // The exporter's blocking HTTP client stays off the async workers.
        let provider = tokio::task::spawn_blocking(move || build(&endpoint, name)).await??;
        global::set_text_map_propagator(TraceContextPropagator::new());
        global::set_tracer_provider(provider.clone());
        let _ = ENABLED.set(true);
        Ok(Self(Some(provider)))
    }

    /// Sends the spans still queued.
    pub async fn stop(self) {
        if let Some(provider) = self.0 {
            let flushed = tokio::task::spawn_blocking(move || provider.shutdown()).await;
            if let Ok(Err(error)) = flushed {
                eprintln!("telemetry shutdown: {error}");
            }
        }
    }
}

fn build(endpoint: &str, service: String) -> Result<SdkTracerProvider, TelemetryError> {
    let exporter = SpanExporter::builder()
        .with_http()
        .with_endpoint(format!("{}/v1/traces", endpoint.trim_end_matches('/')))
        .build()?;
    let processor = BatchSpanProcessor::builder(exporter)
        .with_batch_config(
            BatchConfigBuilder::default()
                .with_max_queue_size(1 << 17)
                .with_max_export_batch_size(4_096)
                .with_scheduled_delay(Duration::from_millis(500))
                .build(),
        )
        .build();
    Ok(SdkTracerProvider::builder()
        .with_resource(Resource::builder().with_service_name(service).build())
        .with_span_processor(processor)
        .build())
}

struct HeaderReader<'a>(&'a HeaderMap);

impl Extractor for HeaderReader<'_> {
    fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).and_then(|value| value.to_str().ok())
    }

    fn keys(&self) -> Vec<&str> {
        self.0.keys().map(HeaderName::as_str).collect()
    }
}

struct HeaderWriter<'a>(&'a mut HeaderMap);

impl Injector for HeaderWriter<'_> {
    fn set(&mut self, key: &str, value: String) {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(key.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            self.0.insert(name, value);
        }
    }
}

/// Middleware: a server span for each request, continuing the caller's
/// trace, around the handler.
pub async fn trace_request(request: Request, next: Next) -> Response {
    let parent = global::get_text_map_propagator(|p| p.extract(&HeaderReader(request.headers())));
    let route = request.extensions().get::<MatchedPath>().map_or_else(
        || request.uri().path().to_owned(),
        |p| p.as_str().to_owned(),
    );
    let tracer = global::tracer("bookstore");
    let span = tracer
        .span_builder(format!("{} {route}", request.method()))
        .with_kind(SpanKind::Server)
        .start_with_context(&tracer, &parent);
    let cx = parent.with_span(span);
    let response = next.run(request).with_context(cx.clone()).await;
    let span = cx.span();
    span.set_attribute(KeyValue::new(
        "http.response.status_code",
        i64::from(response.status().as_u16()),
    ));
    span.end();
    response
}

/// A client span for a call to `service`, and the headers that carry it.
pub fn client_span(service: &str, method: &str, path: &str) -> (Context, HeaderMap) {
    let tracer = global::tracer("bookstore");
    let mut span = tracer
        .span_builder(format!("{method} {service}"))
        .with_kind(SpanKind::Client)
        .start(&tracer);
    span.set_attribute(KeyValue::new("url.path", path.to_owned()));
    let cx = Context::current().with_span(span);
    let mut headers = HeaderMap::new();
    global::get_text_map_propagator(|p| p.inject_context(&cx, &mut HeaderWriter(&mut headers)));
    (cx, headers)
}

/// A span for one database statement, a child of the current span.
pub fn statement_span(sql: &str) -> Context {
    let tracer = global::tracer("bookstore");
    let verb = sql
        .split_whitespace()
        .next()
        .unwrap_or("SQL")
        .to_uppercase();
    let mut span = tracer
        .span_builder(format!("db {verb}"))
        .with_kind(SpanKind::Client)
        .start(&tracer);
    span.set_attribute(KeyValue::new("db.query.text", sql.to_owned()));
    Context::current().with_span(span)
}
