use std::time::{Duration, Instant};

use mysql_async::prelude::Queryable;
use sqlx::mysql::MySqlPoolOptions;
use sqlx::{Connection, Executor, MySqlConnection, Row};
use tokio::time::{sleep, timeout};
use tracing::{Instrument, info, info_span};

use super::super::{ID, Result, async_pool, enable_traces, url};

const UPDATE: &str = "UPDATE pool_lab_probe SET counter=counter+1 WHERE owner_id=?";
const MAX_WAIT: Duration = Duration::from_secs(7);

// Each test owns a different row. Only the observer reads committed results.
struct Probe {
    observer: MySqlConnection,
    owner: u64,
}

impl Probe {
    async fn new() -> sqlx::Result<Self> {
        let mut observer = MySqlConnection::connect(&url("DB_PORT")).await?;
        let owner = observer.fetch_one(ID).await?.try_get(0)?;
        observer
            .execute(
                "CREATE TABLE IF NOT EXISTS pool_lab_probe (
            owner_id BIGINT UNSIGNED PRIMARY KEY, counter INT NOT NULL
        ) ENGINE=InnoDB",
            )
            .await?;
        observer
            .execute("INSERT INTO pool_lab_probe VALUES (CONNECTION_ID(),0)")
            .await?;
        Ok(Self { observer, owner })
    }

    async fn lock_row(&mut self) -> Result {
        self.observer.execute("START TRANSACTION").await?;
        self.observer
            .fetch_one(
                "SELECT counter FROM pool_lab_probe WHERE owner_id=CONNECTION_ID() FOR UPDATE",
            )
            .await?;
        Ok(())
    }

    async fn wait_for_update(&mut self, id: u64) -> Result {
        timeout(Duration::from_secs(2), async {
            loop {
                let running: i64 = sqlx::query_scalar(
                    "SELECT CAST(COUNT(*) AS SIGNED) FROM information_schema.processlist
                     WHERE id=? AND info LIKE 'UPDATE pool_lab_probe%'",
                )
                .bind(id)
                .fetch_one(&mut self.observer)
                .await?;
                if running == 1 {
                    info!(
                        id,
                        owner = self.owner,
                        "MySQL is executing the blocked UPDATE"
                    );
                    return Ok::<_, sqlx::Error>(());
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await??;
        Ok(())
    }

    async fn cancel_update<T: std::fmt::Debug>(
        &mut self,
        id: u64,
        write: impl Future<Output = T>,
    ) -> Result {
        let mut write = std::pin::pin!(write.instrument(info_span!("update", id)));
        tokio::select! {
            result = &mut write => panic!("UPDATE finished before unlock: {result:?}"),
            started = self.wait_for_update(id) => started?,
        }
        assert!(
            timeout(Duration::from_millis(100), &mut write)
                .await
                .is_err()
        );
        Ok(())
    }

    async fn unlock(&mut self) -> Result {
        self.observer.execute("ROLLBACK").await?;
        Ok(())
    }

    async fn counter(&mut self) -> std::result::Result<i32, Box<dyn std::error::Error>> {
        // A locking read also waits for an earlier UPDATE to finish after the caller left.
        let row = timeout(
            MAX_WAIT,
            self.observer.fetch_one(
                "SELECT counter FROM pool_lab_probe WHERE owner_id=CONNECTION_ID() FOR UPDATE",
            ),
        )
        .await??;
        Ok(row.try_get(0)?)
    }

    async fn finish(mut self) -> Result {
        self.observer
            .execute("DELETE FROM pool_lab_probe WHERE owner_id=CONNECTION_ID()")
            .await?;
        self.observer.close().await?;
        Ok(())
    }
}

#[tokio::test]
#[ignore = "requires the lab Compose services"]
async fn cancelled_update() -> Result {
    enable_traces();
    sqlx_cancel(false).await?;
    sqlx_cancel(true).await
}

#[tracing::instrument]
async fn sqlx_cancel(transactional: bool) -> Result {
    let mut probe = Probe::new().await?;
    probe.lock_row().await?;
    let pool = MySqlPoolOptions::new()
        .max_connections(1)
        .connect_lazy(&url("DB_PORT"))?;
    let mut conn = pool.acquire().await?;
    let first: u64 = conn.fetch_one(ID).await?.try_get(0)?;
    cancelled_write(&mut probe, &mut conn, first, transactional).await?;
    drop(conn);
    let blocked = timeout(Duration::from_millis(150), pool.acquire()).await;
    info!(
        first,
        size = pool.size(),
        idle = pool.num_idle(),
        acquire_timed_out = blocked.is_err()
    );
    assert!(blocked.is_err());
    probe.unlock().await?;
    let next: u64 = timeout(MAX_WAIT, pool.fetch_one(ID)).await??.try_get(0)?;
    let committed = probe.counter().await?;
    sqlx::query(UPDATE).bind(probe.owner).execute(&pool).await?;
    let after_retry = probe.counter().await?;
    info!(
        first,
        next, committed, after_retry, "after UPDATE cancellation and unconditional retry"
    );
    pool.close().await;
    probe.finish().await?;
    assert_eq!(first, next);
    assert_eq!(committed, i32::from(!transactional));
    assert_eq!(after_retry, committed + 1);
    Ok(())
}

async fn cancelled_write(
    probe: &mut Probe,
    conn: &mut MySqlConnection,
    first: u64,
    transactional: bool,
) -> Result {
    let update = sqlx::query(UPDATE).bind(probe.owner);
    if transactional {
        let mut tx = conn.begin().await?;
        probe.cancel_update(first, update.execute(&mut *tx)).await?;
        drop(tx);
    } else {
        probe.cancel_update(first, update.execute(conn)).await?;
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires the lab Compose services"]
async fn proxy_disconnect_during_update() -> Result {
    enable_traces();
    let mut probe = Probe::new().await?;
    probe.lock_row().await?;
    let pool = MySqlPoolOptions::new()
        .max_connections(1)
        .connect_lazy(&url("PROXY_PORT"))?;
    let mut conn = pool.acquire().await?;
    let first: u64 = conn.fetch_one(ID).await?.try_get(0)?;
    let start = Instant::now();
    let (result, observed) = tokio::join!(
        timeout(
            MAX_WAIT,
            sqlx::query(UPDATE)
                .bind(probe.owner)
                .execute(&mut *conn)
                .instrument(info_span!("update_via_proxy", first))
        ),
        probe.wait_for_update(first)
    );
    observed?;
    let err = result?.expect_err("proxy should close a silent socket");
    info!(first, elapsed_ms = start.elapsed().as_millis(), %err);
    drop(conn);
    probe.unlock().await?;
    let next: u64 = timeout(MAX_WAIT, pool.fetch_one(ID)).await??.try_get(0)?;
    let committed = probe.counter().await?;
    // Deliberately retry a non-idempotent statement after an ambiguous result.
    sqlx::query(UPDATE).bind(probe.owner).execute(&pool).await?;
    let after_retry = probe.counter().await?;
    info!(
        first,
        next, committed, after_retry, "unconditional retry after EOF"
    );
    pool.close().await;
    probe.finish().await?;
    assert_ne!(first, next);
    assert!(matches!(err, sqlx::Error::Io(_)));
    assert_eq!(committed, 1);
    assert_eq!(after_retry, 2);
    Ok(())
}

#[tokio::test]
#[ignore = "requires the lab Compose services"]
async fn mysql_async_cancelled_update() -> Result {
    enable_traces();
    let mut probe = Probe::new().await?;
    probe.lock_row().await?;
    let opts = mysql_async::PoolOpts::default()
        .with_constraints(mysql_async::PoolConstraints::new(1, 1).expect("single connection"));
    let pool = async_pool("DB_PORT", opts);
    let mut conn = pool.get_conn().await?;
    let first = u64::from(conn.id());
    probe
        .cancel_update(first, conn.exec_drop(UPDATE, (probe.owner,)))
        .await?;
    drop(conn);
    probe.unlock().await?;
    let mut next = timeout(MAX_WAIT, pool.get_conn()).await??;
    let id: u64 = next.query_first(ID).await?.expect("connection id");
    let committed = probe.counter().await?;
    let metrics = pool.metrics();
    info!(
        first,
        next = id,
        committed,
        discarded = metrics
            .discarded_unestablished_connection
            .load(std::sync::atomic::Ordering::Relaxed),
        "mysql_async after UPDATE cancellation"
    );
    drop(next);
    pool.disconnect().await?;
    probe.finish().await?;
    assert_ne!(first, id);
    assert_eq!(committed, 1);
    Ok(())
}

#[tokio::test]
#[ignore = "requires the lab Compose services"]
async fn manual_transaction_crosses_checkout_boundary() -> Result {
    enable_traces();
    let mut probe = Probe::new().await?;
    let pool = MySqlPoolOptions::new()
        .max_connections(1)
        .connect_lazy(&url("DB_PORT"))?;
    let mut conn = pool.acquire().await?;
    let first: u64 = conn.fetch_one(ID).await?.try_get(0)?;
    conn.execute("START TRANSACTION").await?;
    sqlx::query(UPDATE)
        .bind(probe.owner)
        .execute(&mut *conn)
        .await?;
    drop(conn);
    let mut next = pool.acquire().await?;
    let id: u64 = next.fetch_one(ID).await?.try_get(0)?;
    let inherited: i32 = sqlx::query_scalar("SELECT counter FROM pool_lab_probe WHERE owner_id=?")
        .bind(probe.owner)
        .fetch_one(&mut *next)
        .await?;
    let external: i32 = probe
        .observer
        .fetch_one("SELECT counter FROM pool_lab_probe WHERE owner_id=CONNECTION_ID()")
        .await?
        .try_get(0)?;
    next.execute("ROLLBACK").await?;
    let final_value = probe.counter().await?;
    // Repeat the same write with a SQLx transaction guard instead of raw START.
    let mut tx = next.begin().await?;
    sqlx::query(UPDATE)
        .bind(probe.owner)
        .execute(&mut *tx)
        .await?;
    drop(tx);
    drop(next);
    let mut clean = pool.acquire().await?;
    let clean_id: u64 = clean.fetch_one(ID).await?.try_get(0)?;
    let guarded: i32 = sqlx::query_scalar("SELECT counter FROM pool_lab_probe WHERE owner_id=?")
        .bind(probe.owner)
        .fetch_one(&mut *clean)
        .await?;
    info!(
        first,
        next = id,
        inherited,
        external,
        final_value,
        clean_id,
        guarded,
        "manual vs managed transaction"
    );
    drop(clean);
    pool.close().await;
    probe.finish().await?;
    assert_eq!(id, first);
    assert_eq!((inherited, external, final_value), (1, 0, 0));
    assert_eq!((clean_id, guarded), (first, 0));
    Ok(())
}

#[tokio::test]
#[ignore = "requires the lab MySQL service"]
async fn next_begin_can_commit_previous_write() -> Result {
    enable_traces();
    for managed in [false, true] {
        next_borrower(managed).await?;
    }
    Ok(())
}

#[tracing::instrument]
async fn next_borrower(managed: bool) -> Result {
    let mut probe = Probe::new().await?;
    let pool = MySqlPoolOptions::new()
        .max_connections(1)
        .connect_lazy(&url("DB_PORT"))?;
    let mut first = pool.acquire().await?;
    let first_id: u64 = first.fetch_one(ID).await?.try_get(0)?;
    if managed {
        let mut tx = first.begin().await?;
        sqlx::query(UPDATE)
            .bind(probe.owner)
            .execute(&mut *tx)
            .await?;
        drop(tx);
    } else {
        first.execute("START TRANSACTION").await?;
        sqlx::query(UPDATE)
            .bind(probe.owner)
            .execute(&mut *first)
            .await?;
    }
    drop(first);
    let mut second = pool.acquire().await?;
    let second_id: u64 = second.fetch_one(ID).await?.try_get(0)?;
    assert_eq!(first_id, second_id);
    let read = "SELECT counter FROM pool_lab_probe WHERE owner_id=CONNECTION_ID()";
    let before: i32 = probe.observer.fetch_one(read).await?.try_get(0)?;
    let mut tx = second.begin().await?;
    let at_begin: i32 = probe.observer.fetch_one(read).await?.try_get(0)?;
    sqlx::query(UPDATE)
        .bind(probe.owner)
        .execute(&mut *tx)
        .await?;
    tx.rollback().await?;
    let after = probe.counter().await?;
    info!(
        first_id,
        second_id, before, at_begin, after, "second borrower rolled back"
    );
    assert_eq!(
        (before, at_begin, after),
        (0, i32::from(!managed), i32::from(!managed))
    );
    drop(second);
    pool.close().await;
    probe.finish().await
}

#[tokio::test]
#[ignore = "requires the lab Compose services"]
async fn lock_timeout_rolls_back_one_statement() -> Result {
    enable_traces();
    let mut locked = Probe::new().await?;
    let mut free = Probe::new().await?;
    let mut conn = MySqlConnection::connect(&url("DB_PORT")).await?;
    conn.execute("SET SESSION innodb_lock_wait_timeout=1")
        .await?;
    locked.lock_row().await?;
    for commit in [false, true] {
        let mut tx = conn.begin().await?;
        sqlx::query(UPDATE)
            .bind(free.owner)
            .execute(&mut *tx)
            .await?;
        let error = timeout(
            MAX_WAIT,
            sqlx::query(UPDATE).bind(locked.owner).execute(&mut *tx),
        )
        .await?
        .expect_err("locked row must time out");
        let number = error
            .as_database_error()
            .and_then(|e| e.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>())
            .map(|e| e.number());
        assert_eq!(number, Some(1205));
        if commit {
            tx.commit().await?;
        } else {
            tx.rollback().await?;
        }
        let value = free.counter().await?;
        info!(
            commit,
            ?number,
            value,
            "first statement after lock timeout on second"
        );
        assert_eq!(value, i32::from(commit));
    }
    locked.unlock().await?;
    assert_eq!(locked.counter().await?, 0);
    conn.close().await?;
    locked.finish().await?;
    free.finish().await
}
#[cfg(feature = "telemetry")]
mod telemetry;
