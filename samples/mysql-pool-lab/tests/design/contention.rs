use std::time::{Duration, Instant};

use sqlx::mysql::MySqlPoolOptions;
use sqlx::{Connection, Executor, MySqlConnection, Row};
use tokio::time::timeout;
use tracing::{Instrument, info, info_span};

use super::{ID, Result, direct, number, url};

const PLAN: &str = "EXPLAIN UPDATE lab_item SET qty=qty+1 WHERE tenant_id=7 AND sku=128";
const OTHER: &str = "UPDATE lab_item SET qty=qty+1 WHERE id=1";

#[tokio::test]
#[ignore = "requires only the lab MySQL service"]
async fn index_and_pool() -> Result {
    let mut db = direct().await?;
    db.execute(
        "CREATE TABLE lab_item (
        id INT PRIMARY KEY, tenant_id INT NOT NULL, sku INT NOT NULL, qty INT NOT NULL
    ) ENGINE=InnoDB",
    )
    .await?;
    db.execute(
        "INSERT INTO lab_item WITH RECURSIVE seq(n) AS (
        SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<128
    ) SELECT n, 7, n, 0 FROM seq",
    )
    .await?;
    for indexed in [false, true] {
        if indexed {
            db.execute("ALTER TABLE lab_item ADD UNIQUE KEY by_sku(tenant_id, sku)")
                .await?;
        }
        for repeatable in [true, false] {
            compete(&mut db, indexed, repeatable).await?;
        }
    }
    db.execute("DROP TABLE lab_item").await?;
    db.close().await?;
    Ok(())
}

#[tracing::instrument(skip(db))]
async fn compete(db: &mut MySqlConnection, indexed: bool, repeatable: bool) -> Result {
    let plan = db.fetch_one(PLAN).await?;
    let access: &str = plan.try_get("type")?;
    let key: Option<&str> = plan.try_get("key")?;
    let estimate: u64 = plan.try_get("rows")?;
    info!(access, ?key, estimate, "plan");
    assert_eq!(key == Some("by_sku"), indexed);
    let pool = MySqlPoolOptions::new()
        .max_connections(1)
        .connect(&url("DB_PORT"))
        .await?;
    let mut worker = pool.acquire().await?;
    worker
        .execute("SET SESSION innodb_lock_wait_timeout=1")
        .await?;
    let id: u64 = worker.fetch_one(ID).await?.try_get(0)?;
    db.execute(if repeatable {
        "SET TRANSACTION ISOLATION LEVEL REPEATABLE READ"
    } else {
        "SET TRANSACTION ISOLATION LEVEL READ COMMITTED"
    })
    .await?;
    let mut tx = db.begin().await?;
    let statement = PLAN
        .strip_prefix("EXPLAIN ")
        .expect("explain the same UPDATE");
    let affected = tx.execute(statement).await?.rows_affected();
    assert_eq!(affected, 1);
    let started = Instant::now();
    let expected_block = repeatable && !indexed;
    let change = async {
        let result = worker.execute(OTHER).await;
        drop(worker);
        result
    }
    .instrument(info_span!("update_id_1", id));
    let watch = async {
        let start = Instant::now();
        let acquired = timeout(Duration::from_millis(150), pool.acquire()).await;
        info!(
            id,
            elapsed_us = start.elapsed().as_micros(),
            timed_out = acquired.is_err(),
            size = pool.size(),
            idle = pool.num_idle(),
            "third request"
        );
        assert_eq!(acquired.is_err(), expected_block);
        if let Ok(conn) = acquired {
            let mut conn = conn?;
            let actual: u64 = conn.fetch_one(ID).await?.try_get(0)?;
            assert_eq!(actual, id);
        }
        Ok::<_, Box<dyn std::error::Error>>(())
    }
    .instrument(info_span!("next_acquire"));
    let (result, checked) = tokio::join!(biased; change, watch);
    checked?;
    let code = result.as_ref().err().and_then(number);
    info!(
        id,
        ?code,
        elapsed_ms = started.elapsed().as_millis(),
        "competing update and checkout"
    );
    if expected_block {
        assert_eq!(code, Some(1205));
    } else {
        assert_eq!(result?.rows_affected(), 1);
    }
    tx.rollback().await?;
    let next: u64 = pool.fetch_one(ID).await?.try_get(0)?;
    assert_eq!(id, next);
    pool.close().await;
    Ok(())
}
