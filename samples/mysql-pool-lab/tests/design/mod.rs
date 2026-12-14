//! Isolated InnoDB experiments. Only drop tables created by this run.
mod contention;
mod duplicate;
mod replay;

use sqlx::{Connection, Executor, MySqlConnection, Row};
use tracing::info;

use super::{ID, Result, enable_traces, url};

async fn direct() -> sqlx::Result<MySqlConnection> {
    enable_traces();
    MySqlConnection::connect(&url("DB_PORT")).await
}

fn number(err: &sqlx::Error) -> Option<u16> {
    err.as_database_error()?
        .try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>()
        .map(|e| e.number())
}

#[tokio::test]
#[ignore = "requires the lab MySQL service"]
async fn columns_can_redirect_update() -> Result {
    let mut db = direct().await?;
    let rows = sqlx::raw_sql(include_str!("../receipt_columns.sql"))
        .fetch_all(&mut db)
        .await?;
    let expected = [
        ("before", 7, 1, 2, 0, 1),
        ("positional", 7, 2, 1, 1, 0),
        ("named", 7, 1, 2, 0, 1),
    ];
    assert_eq!(rows.len(), expected.len());
    for (row, wanted) in rows.iter().zip(expected) {
        let phase: &str = row.try_get("phase")?;
        let tenant: i32 = row.try_get("tenant_id")?;
        let request: i32 = row.try_get("request_id")?;
        let target: i32 = row.try_get("counter_id")?;
        let one: i32 = row.try_get("counter_1")?;
        let two: i32 = row.try_get("counter_2")?;
        info!(phase, tenant, request, target, one, two, "before rollback");
        assert_eq!((phase, tenant, request, target, one, two), wanted);
    }
    db.close().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires MySQL 8.4 with restrict_fk_on_non_standard_key enabled"]
async fn foreign_key_scope() -> Result {
    let mut db = direct().await?;
    let (setting, checks): (i64, i64) = sqlx::query_as(
        "SELECT CAST(@@restrict_fk_on_non_standard_key AS SIGNED),
                CAST(@@session.foreign_key_checks AS SIGNED)",
    )
    .fetch_one(&mut db)
    .await?;
    assert_eq!((setting, checks), (1, 1));
    db.execute(
        "CREATE TABLE lab_counter (
        tenant_id INT NOT NULL, counter_id INT NOT NULL,
        PRIMARY KEY (tenant_id, counter_id)
    ) ENGINE=InnoDB",
    )
    .await?;
    db.execute(
        "CREATE TABLE lab_receipt (
        tenant_id INT NOT NULL, request_id INT NOT NULL, counter_id INT NOT NULL,
        PRIMARY KEY (tenant_id, request_id)
    ) ENGINE=InnoDB",
    )
    .await?;
    db.execute("INSERT INTO lab_counter VALUES (7,1), (7,2), (8,3)")
        .await?;
    let partial = db
        .execute(
            "ALTER TABLE lab_receipt ADD FOREIGN KEY (tenant_id)
        REFERENCES lab_counter(tenant_id)",
        )
        .await
        .expect_err("non-unique parent key");
    assert_eq!(number(&partial), Some(6125));

    let wrong = "INSERT INTO lab_receipt VALUES (7,42,3)";
    db.execute(wrong).await?;
    let orphan: i64 = db
        .fetch_one(
            "SELECT COUNT(*) FROM lab_receipt r
        LEFT JOIN lab_counter c USING (tenant_id, counter_id)
        WHERE c.counter_id IS NULL",
        )
        .await?
        .try_get(0)?;
    assert_eq!(orphan, 1);
    let matched = db
        .fetch_one(
            "SELECT COUNT(*) FROM lab_receipt r
         JOIN lab_counter c USING (tenant_id, counter_id)",
        )
        .await?
        .try_get::<i64, _>(0)?;
    let owner: i32 = db
        .fetch_one(
            "SELECT c.tenant_id FROM lab_receipt r
         JOIN lab_counter c USING (counter_id) WHERE r.tenant_id=7",
        )
        .await?
        .try_get(0)?;
    info!(orphan, matched, owner, "receipt lookup without foreign key");
    assert_eq!((matched, owner), (0, 8));
    let constraint = "ALTER TABLE lab_receipt ADD FOREIGN KEY (tenant_id, counter_id)
        REFERENCES lab_counter(tenant_id, counter_id) ON DELETE RESTRICT";
    let migration = db.execute(constraint).await.expect_err("orphan exists");
    assert_eq!(number(&migration), Some(1452));
    db.execute("DELETE FROM lab_receipt WHERE tenant_id=7 AND request_id=42")
        .await?;
    db.execute(constraint).await?;
    let rejected = db.execute(wrong).await.expect_err("wrong tenant");
    assert_eq!(number(&rejected), Some(1452));
    db.execute("INSERT INTO lab_receipt VALUES (7,42,1)")
        .await?;
    let delete = db
        .execute("DELETE FROM lab_counter WHERE tenant_id=7 AND counter_id=1")
        .await
        .expect_err("a receipt still references the parent");
    assert_eq!(number(&delete), Some(1451));
    info!(setting, checks, orphan, partial = ?number(&partial), migration = ?number(&migration),
        mismatched = ?number(&rejected), parent_delete = ?number(&delete), "foreign key scope");
    db.execute("DROP TABLE lab_receipt").await?;
    db.execute("DROP TABLE lab_counter").await?;
    db.close().await?;
    Ok(())
}
