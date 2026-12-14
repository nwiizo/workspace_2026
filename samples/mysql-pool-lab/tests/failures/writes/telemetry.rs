//! Opt-in replay against the local OTLP collector. No application credentials are exported.
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::time::Duration;

use opentelemetry::metrics::Meter;
use opentelemetry::trace::{Span, TraceContextExt, Tracer};
use opentelemetry::{Context, KeyValue};
use opentelemetry_sdk::logs::SdkLogger;
use opentelemetry_sdk::trace::SdkTracer;
use sqlx::mysql::MySqlPoolOptions;
use sqlx::{Executor, MySqlPool, Row};
use tokio::time::{sleep, timeout};

use super::{ID, Probe, Result, cancelled_write, url};
use crate::telemetry::event;

const PAUSE: Duration = Duration::from_secs(2);

#[test]
#[ignore = "requires the telemetry profile and POOL_OTLP_PORT"]
fn observe_cancellation() -> Result {
    crate::telemetry::observe(replay)
}

#[derive(Default)]
struct Counts {
    opens: AtomicU64,
    deadlines: AtomicU64,
    committed: AtomicU64,
    delay_checkout: AtomicBool,
}

async fn sample(pool: &MySqlPool, counts: &Counts, meter: Meter) {
    let size = meter.u64_gauge("lab_pool_size").build();
    let idle = meter.u64_gauge("lab_pool_idle").build();
    let opens = meter.u64_gauge("lab_pool_opens").build();
    let deadlines = meter.u64_gauge("lab_acquire_deadlines").build();
    let committed = meter.u64_gauge("lab_committed_updates").build();
    loop {
        size.record(u64::from(pool.size()), &[]);
        idle.record(pool.num_idle() as u64, &[]);
        opens.record(counts.opens.load(Relaxed), &[]);
        deadlines.record(counts.deadlines.load(Relaxed), &[]);
        committed.record(counts.committed.load(Relaxed), &[]);
        sleep(Duration::from_millis(80)).await;
    }
}

async fn replay(tracer: SdkTracer, meter: Meter, logger: SdkLogger) -> Result {
    let counts = Arc::new(Counts::default());
    let opens = counts.clone();
    let delay = counts.clone();
    let pool = MySqlPoolOptions::new()
        .max_connections(1)
        .after_connect(move |_, _| {
            opens.opens.fetch_add(1, Relaxed);
            Box::pin(async { Ok(()) })
        })
        .before_acquire(move |_, _| {
            let wait = delay.delay_checkout.swap(false, Relaxed);
            Box::pin(async move {
                if wait {
                    std::future::pending::<()>().await;
                }
                Ok(true)
            })
        })
        .connect(&url("DB_PORT"))
        .await?;
    let experiment = async {
        sleep(PAUSE).await;
        for transactional in [false, true] {
            observe_write(&tracer, &logger, &pool, &counts, transactional).await?;
            sleep(PAUSE).await;
        }
        let mut span = tracer.start("Cancel during before_acquire");
        counts.delay_checkout.store(true, Relaxed);
        assert!(timeout(PAUSE, pool.acquire()).await.is_err());
        assert!(!counts.delay_checkout.load(Relaxed));
        counts.deadlines.fetch_add(1, Relaxed);
        assert_eq!(pool.size(), 0);
        span.end();
        sleep(PAUSE).await;
        let mut span = tracer.start("Open replacement connection");
        let next: u64 = pool.fetch_one(ID).await?.try_get(0)?;
        span.set_attribute(KeyValue::new("mysql.connection.id", next.to_string()));
        span.end();
        sleep(PAUSE).await;
        assert_eq!(counts.opens.load(Relaxed), 2);
        Ok::<(), Box<dyn std::error::Error>>(())
    };
    let result = tokio::select! {
        result = experiment => result,
        () = sample(&pool, &counts, meter) => unreachable!(),
    };
    pool.close().await;
    result
}

async fn observe_write(
    tracer: &SdkTracer,
    logger: &SdkLogger,
    pool: &MySqlPool,
    counts: &Counts,
    transactional: bool,
) -> Result {
    let mode = if transactional {
        "Transaction"
    } else {
        "Autocommit"
    };
    let root = tracer.start(if transactional {
        "Transaction rollback"
    } else {
        "Autocommit after timeout"
    });
    println!(
        "transactional={transactional} trace_id={}",
        root.span_context().trace_id()
    );
    let context = Context::new().with_span(root);
    let mut probe = Probe::new().await?;
    let mut lock = tracer.start_with_context("Observer holds row lock", &context);
    probe.lock_row().await?;
    let mut borrow = tracer.start_with_context("Acquire connection", &context);
    let mut conn = pool.acquire().await?;
    let first: u64 = conn.fetch_one(ID).await?.try_get(0)?;
    context
        .span()
        .set_attribute(KeyValue::new("mysql.connection.id", first.to_string()));
    borrow.end();
    let mut write = tracer.start_with_context("UPDATE cancelled by caller", &context);
    cancelled_write(&mut probe, &mut conn, first, transactional).await?;
    drop(conn);
    write.end();
    event(
        logger,
        &context,
        format!(
            "{mode} | MySQL #{first} | Caller stopped waiting for UPDATE after 100 ms of lock wait"
        ),
    );
    let mut waiting = tracer.start_with_context("Next acquire times out", &context);
    assert!(timeout(PAUSE, pool.acquire()).await.is_err());
    counts.deadlines.fetch_add(1, Relaxed);
    waiting.end();
    event(
        logger,
        &context,
        format!(
            "{mode} | MySQL #{first} | Next acquire timed out after 2 s, size={}, idle={}",
            pool.size(),
            pool.num_idle()
        ),
    );
    probe.unlock().await?;
    lock.end();
    let mut reuse = tracer.start_with_context("Reacquire after unlock", &context);
    let next: u64 = pool.fetch_one(ID).await?.try_get(0)?;
    reuse.end();
    assert_eq!(first, next);
    let mut read = tracer.start_with_context("Read committed counter", &context);
    let committed = probe.counter().await?;
    read.set_attribute(KeyValue::new("mysql.counter", i64::from(committed)));
    read.end();
    event(
        logger,
        &context,
        format!("{mode} | MySQL #{next} | After unlock, observer read counter={committed}"),
    );
    assert_eq!(committed, i32::from(!transactional));
    counts.committed.fetch_add(committed as u64, Relaxed);
    probe.finish().await?;
    context.span().end();
    Ok(())
}
