use std::sync::atomic::Ordering::Relaxed;
use std::time::Duration;

use opentelemetry::metrics::Meter;
use opentelemetry::trace::{Span, TraceContextExt, Tracer};
use opentelemetry::{Context, KeyValue};
use opentelemetry_sdk::logs::SdkLogger;
use opentelemetry_sdk::trace::SdkTracer;

use super::{event, observe};
use crate::{ROUNDS, Result, Samples, WIDTH, async_pool, borrow_and_return};

#[test]
#[ignore = "requires the telemetry profile and POOL_OTLP_PORT"]
fn observe_bursts() -> Result {
    observe(replay)
}

async fn replay(tracer: SdkTracer, meter: Meter, logger: SdkLogger) -> Result {
    let ids = meter.u64_gauge("lab_distinct_connections").build();
    let drops = meter.u64_gauge("lab_discarded_connections").build();
    let mut cases = [0, 30].map(|seconds| {
        let opts = mysql_async::PoolOpts::default()
            .with_inactive_connection_ttl(Duration::from_secs(seconds));
        (seconds, async_pool("DB_PORT", opts), Samples::default())
    });
    // Alternate two independent pools, exporting a snapshot every ten rounds.
    for end in (10..=ROUNDS).step_by(10) {
        let root = tracer.start("Compare ten bursts per pool");
        let context = Context::new().with_span(root);
        for (seconds, pool, samples) in &mut cases {
            let mut span = tracer
                .start_with_context(format!("16 connections x 10 / TTL {seconds}s"), &context);
            for round in end - 9..=end {
                borrow_and_return(pool, samples, round).await?;
            }
            let discarded = pool
                .metrics()
                .discarded_superfluous_connection
                .load(Relaxed);
            let count = samples.ids.len();
            let labels = [KeyValue::new("ttl", format!("{seconds}s"))];
            ids.record(count as u64, &labels);
            drops.record(discarded as u64, &labels);
            span.set_attribute(KeyValue::new("pool.distinct_ids", count as i64));
            span.set_attribute(KeyValue::new("pool.discarded", discarded as i64));
            span.end();
            let excess = if *seconds == 0 { WIDTH - 10 } else { 0 };
            assert_eq!(count, WIDTH + (end - 1) * excess);
            assert_eq!(discarded, end * excess);
            let message = format!(
                "mysql_async | TTL {seconds}s | rounds={end} | distinct IDs={count} | discarded={discarded}"
            );
            println!(
                "{message} trace_id={}",
                context.span().span_context().trace_id()
            );
            event(&logger, &context, message);
        }
        context.span().end();
        tokio::time::sleep(Duration::from_millis(1500)).await;
    }
    for (_, pool, _) in cases {
        pool.disconnect().await?;
    }
    Ok(())
}
