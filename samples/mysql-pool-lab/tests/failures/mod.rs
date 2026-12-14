mod writes;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sqlx::mysql::MySqlPoolOptions;
use sqlx::{Executor, Row};
use tokio::time::timeout;
use tracing::info;

use super::{ID, Result, enable_traces, url, wait_until};

#[tokio::test]
#[ignore = "requires the lab Compose services"]
async fn cancelling_acquire_before_and_after_checkout() -> Result {
    enable_traces();
    let in_hook = Arc::new(AtomicBool::new(false));
    let signal = in_hook.clone();
    let pool = MySqlPoolOptions::new()
        .max_connections(1)
        .before_acquire(move |_, _| {
            signal.store(true, Ordering::SeqCst);
            Box::pin(std::future::pending())
        })
        .connect_lazy(&url("DB_PORT"))?;
    // The hook runs only on a reused connection.
    let mut held = pool.acquire().await?;
    let first: u64 = held.fetch_one(ID).await?.try_get(0)?;
    let deadline = Duration::from_millis(150);
    assert!(timeout(deadline, pool.acquire()).await.is_err());
    assert!(!in_hook.load(Ordering::SeqCst));
    assert_eq!(pool.size(), 1);
    info!(
        first,
        size = pool.size(),
        idle = pool.num_idle(),
        "cancelled in queue"
    );
    drop(held);
    wait_until(|| pool.num_idle() == 1).await;
    assert!(timeout(deadline, pool.acquire()).await.is_err());
    assert!(in_hook.load(Ordering::SeqCst));
    info!(
        size = pool.size(),
        idle = pool.num_idle(),
        "cancelled inside before_acquire"
    );
    assert_eq!(pool.size(), 0);
    let next: u64 = pool.fetch_one(ID).await?.try_get(0)?;
    assert_ne!(first, next);
    info!(first, next, "replaced connection");
    pool.close().await;
    Ok(())
}
