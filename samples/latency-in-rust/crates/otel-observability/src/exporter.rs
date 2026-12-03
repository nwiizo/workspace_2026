//! A span exporter that waits a fixed time per export and counts spans.
//!
//! The wait stands in for serializing and sending a batch over the network.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{SpanData, SpanExporter};

#[derive(Debug, Clone, Default)]
pub struct CountingExporter {
    delay: Duration,
    exported: Arc<AtomicUsize>,
    calls: Arc<AtomicUsize>,
}

impl CountingExporter {
    pub fn new(delay: Duration) -> Self {
        Self {
            delay,
            ..Self::default()
        }
    }

    /// Spans received so far.
    pub fn exported(&self) -> usize {
        self.exported.load(Ordering::Relaxed)
    }

    /// Calls to `export` so far.
    pub fn calls(&self) -> usize {
        self.calls.load(Ordering::Relaxed)
    }
}

impl SpanExporter for CountingExporter {
    async fn export(&self, batch: Vec<SpanData>) -> OTelSdkResult {
        if !self.delay.is_zero() {
            // The SDK drives this future with a blocking executor, so a blocking
            // sleep models a synchronous network call.
            std::thread::sleep(self.delay);
        }
        self.calls.fetch_add(1, Ordering::Relaxed);
        self.exported.fetch_add(batch.len(), Ordering::Relaxed);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opentelemetry::trace::{Tracer, TracerProvider};
    use opentelemetry_sdk::trace::SdkTracerProvider;

    #[test]
    fn simple_processor_exports_each_span_on_end() {
        let exporter = CountingExporter::new(Duration::ZERO);
        let provider = SdkTracerProvider::builder()
            .with_simple_exporter(exporter.clone())
            .build();
        let tracer = provider.tracer("test");
        for _ in 0..3 {
            tracer.in_span("work", |_| {});
        }
        assert_eq!(exporter.exported(), 3);
        assert_eq!(exporter.calls(), 3);
        provider.shutdown().expect("shutdown succeeds");
    }
}
