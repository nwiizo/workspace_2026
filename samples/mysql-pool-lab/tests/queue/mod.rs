//! Compare successful checkouts of the same MySQL session with and without a queue.
use std::time::{Duration, Instant};

use sqlx::mysql::MySqlPoolOptions;
use sqlx::{Executor, MySqlPool, Row};
use tokio::time::timeout;
use tracing::{Instrument, info, info_span};

use super::{ID, Result, enable_traces, url, wait_until};

const PAIRS: usize = 21;
const HOLD: Duration = Duration::from_millis(150);

#[tokio::test]
#[ignore = "requires only the lab MySQL service"]
async fn successful_checkout() -> Result {
    enable_traces();
    let pool = MySqlPoolOptions::new()
        .max_connections(2)
        .connect(&url("DB_PORT"))
        .await?;
    // Keep the first slot occupied throughout. Only the second slot can serve probes.
    let mut occupied = pool.acquire().await?;
    let first: u64 = occupied.fetch_one(ID).await?.try_get(0)?;
    let mut warm = pool.acquire().await?;
    let expected: u64 = warm.fetch_one(ID).await?.try_get(0)?;
    assert_ne!(first, expected);
    drop(warm);
    let mut free = Vec::new();
    let mut queued = Vec::new();
    for round in 0..PAIRS {
        for busy in [round % 2 == 0, round % 2 != 0] {
            wait_until(|| pool.num_idle() == 1).await;
            let sample = measure(&pool, busy, expected)
                .instrument(info_span!("checkout", round, busy))
                .await?;
            if busy {
                queued.push(sample);
            } else {
                free.push(sample);
            }
        }
    }
    report("free", &free);
    report("queued", &queued);
    drop(occupied);
    pool.close().await;
    Ok(())
}

#[derive(Debug)]
struct Sample {
    before_drop: Duration,
    acquire: Duration,
    query: Duration,
}

async fn measure(pool: &MySqlPool, busy: bool, expected: u64) -> sqlx::Result<Sample> {
    let blocker = if busy {
        Some(pool.acquire().await?)
    } else {
        None
    };
    let idle = pool.num_idle();
    assert_eq!(idle, usize::from(!busy));
    let (mut conn, before_drop, acquire) = async {
        let start = Instant::now();
        let mut request = std::pin::pin!(pool.acquire());
        let mut before_drop = Duration::ZERO;
        if let Some(conn) = blocker {
            // Time out the borrow only. Keep polling the very same request after drop.
            assert!(timeout(HOLD, &mut request).await.is_err());
            before_drop = start.elapsed();
            drop(conn);
        }
        let conn = request.await?;
        Ok::<_, sqlx::Error>((conn, before_drop, start.elapsed()))
    }
    .instrument(info_span!("acquire"))
    .await?;
    let (id, query) = async {
        let start = Instant::now();
        let id: u64 = conn.fetch_one(ID).await?.try_get(0)?;
        Ok::<_, sqlx::Error>((id, start.elapsed()))
    }
    .instrument(info_span!("query"))
    .await?;
    assert_eq!(id, expected);
    info!(
        id,
        idle,
        before_drop_us = before_drop.as_micros(),
        acquire_us = acquire.as_micros(),
        remaining_us = (acquire - before_drop).as_micros(),
        query_us = query.as_micros()
    );
    Ok(Sample {
        before_drop,
        acquire,
        query,
    })
}

fn report(case: &str, samples: &[Sample]) {
    let median = |field: fn(&Sample) -> Duration| {
        let mut values: Vec<_> = samples.iter().map(field).collect();
        values.sort_unstable();
        values[PAIRS / 2].as_micros()
    };
    println!(
        "{case} n={PAIRS} median_us before_drop={} acquire={} remaining={} query={}",
        median(|s| s.before_drop),
        median(|s| s.acquire),
        median(|s| s.acquire - s.before_drop),
        median(|s| s.query)
    );
}
