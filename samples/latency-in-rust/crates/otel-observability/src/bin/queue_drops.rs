//! Spans the `BatchSpanProcessor` discards when its queue is full.
//!
//! Defaults in the Rust SDK 0.33: queue 2,048 spans, batches of 512, export
//! every 5 s or when a batch fills. The processor logs the first drop once and
//! reports the total only at shutdown, so drops are easy to miss.
//!
//! ```sh
//! cargo run --release -p otel-observability --bin queue_drops
//! ```

use std::error::Error;
use std::time::{Duration, Instant};

use latency_measure::sleep_until;
use opentelemetry::trace::{Tracer, TracerProvider};
use opentelemetry_sdk::trace::{BatchConfigBuilder, BatchSpanProcessor, SdkTracerProvider};
use otel_observability::exporter::CountingExporter;

const SPANS: usize = 10_000;

fn main() -> Result<(), Box<dyn Error>> {
    println!("{SPANS} spans per row; default batch config (queue 2048, batch 512, delay 5 s)");
    println!(
        "{:<26} {:<16} {:>9} {:>9} {:>8}",
        "arrival", "export per batch", "exported", "dropped", "batches"
    );
    for (arrival, rate) in [
        ("burst (as fast as possible)", None),
        ("5,000 spans/s", Some(5_000.0)),
    ] {
        for delay_ms in [0, 50, 200] {
            let exporter = CountingExporter::new(Duration::from_millis(delay_ms));
            let processor = BatchSpanProcessor::builder(exporter.clone())
                .with_batch_config(BatchConfigBuilder::default().build())
                .build();
            let provider = SdkTracerProvider::builder()
                .with_span_processor(processor)
                .build();
            let tracer = provider.tracer("drops");
            let started = Instant::now();
            for index in 0..SPANS {
                if let Some(rate) = rate {
                    sleep_until(started + Duration::from_secs_f64(index as f64 / rate));
                }
                tracer.in_span("request", |_| {});
            }
            provider.force_flush()?;
            provider.shutdown()?;
            let exported = exporter.exported();
            println!(
                "{arrival:<26} {:<16} {exported:>9} {:>9} {:>8}",
                format!("{delay_ms} ms"),
                SPANS.saturating_sub(exported),
                exporter.calls(),
            );
        }
    }
    Ok(())
}
