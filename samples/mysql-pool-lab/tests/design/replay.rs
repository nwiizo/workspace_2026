use sqlx::{Connection, Executor, MySqlConnection, Row};
use std::time::Duration;
use tokio::time::{sleep, timeout};
use tracing::info;

use super::{Result, direct, number};

#[derive(Debug, PartialEq)]
enum Outcome {
    Applied(i32),
    Replayed(i32),
    Conflict,
}

#[tracing::instrument(skip(conn))]
async fn apply(
    conn: &mut MySqlConnection,
    owner: i32,
    request: i32,
    delta: i32,
) -> sqlx::Result<Outcome> {
    let mut tx = conn.begin().await?;
    // Serialize attempts on this counter before taking locks in the child table.
    sqlx::query("SELECT owner_id FROM lab_total WHERE owner_id=? FOR UPDATE")
        .bind(owner)
        .fetch_one(&mut *tx)
        .await?;
    let insert =
        sqlx::query("INSERT INTO lab_request (owner_id, request_id, delta) VALUES (?, ?, ?)")
            .bind(owner)
            .bind(request)
            .bind(delta)
            .execute(&mut *tx)
            .await;
    if let Err(error) = insert {
        tx.rollback().await?;
        if number(&error) != Some(1062) {
            return Err(error);
        }
        let (saved_delta, saved_value): (i32, i32) = sqlx::query_as(
            "SELECT delta, value_after FROM lab_request WHERE owner_id=? AND request_id=?",
        )
        .bind(owner)
        .bind(request)
        .fetch_one(&mut *conn)
        .await?;
        info!(
            mysql_error = 1062,
            saved_delta, saved_value, "duplicate request"
        );
        return Ok(if saved_delta == delta {
            Outcome::Replayed(saved_value)
        } else {
            Outcome::Conflict
        });
    }

    sqlx::query("UPDATE lab_total SET value_now=value_now+? WHERE owner_id=?")
        .bind(delta)
        .bind(owner)
        .execute(&mut *tx)
        .await?;
    let value: i32 = sqlx::query_scalar("SELECT value_now FROM lab_total WHERE owner_id=?")
        .bind(owner)
        .fetch_one(&mut *tx)
        .await?;
    sqlx::query("UPDATE lab_request SET value_after=? WHERE owner_id=? AND request_id=?")
        .bind(value)
        .bind(owner)
        .bind(request)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(Outcome::Applied(value))
}

// Reproduce the cycle that occurred when both requests inserted the child first.
// Both branches roll back, including the survivor. Do not assume a particular victim.
async fn child_first(a: &mut MySqlConnection, b: &mut MySqlConnection) -> Result {
    const CLAIM: &str = "INSERT INTO lab_request VALUES (7,42,1,NULL)";
    let mut first = a.begin().await?;
    first.execute(CLAIM).await?;
    let mut second = b.begin().await?;
    let id: u64 = second.fetch_one(super::ID).await?.try_get(0)?;
    let contender = async {
        let result = second.execute(CLAIM).await;
        second.rollback().await?;
        Ok::<_, sqlx::Error>(result)
    };
    let update = async {
        loop {
            let running: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM information_schema.processlist
                 WHERE id=? AND info LIKE 'INSERT INTO lab_request%'",
            )
            .bind(id)
            .fetch_one(&mut *first)
            .await?;
            if running == 1 {
                break;
            }
            sleep(Duration::from_millis(5)).await;
        }
        let result = first
            .execute("UPDATE lab_total SET value_now=value_now+1 WHERE owner_id=7")
            .await;
        first.rollback().await?;
        Ok::<_, sqlx::Error>(result)
    };
    let (insert, change) = timeout(Duration::from_secs(7), async {
        tokio::try_join!(contender, update)
    })
    .await??;
    let errors: Vec<_> = [insert, change]
        .into_iter()
        .filter_map(|r| r.err())
        .collect();
    info!(?errors, "child first");
    assert_eq!(errors.len(), 1);
    assert_eq!(number(&errors[0]), Some(1213));
    Ok(())
}

#[tokio::test]
#[ignore = "requires only the lab MySQL service"]
async fn repeated_request() -> Result {
    let mut a = direct().await?;
    let mut b = direct().await?;
    a.execute(
        "CREATE TEMPORARY TABLE attempts (
        row_id BIGINT AUTO_INCREMENT PRIMARY KEY, owner_id INT NOT NULL, request_id INT NOT NULL
    ) ENGINE=InnoDB",
    )
    .await?;
    let inserted = a
        .execute("INSERT INTO attempts(owner_id, request_id) VALUES (7,42),(7,42)")
        .await?;
    assert_eq!(inserted.rows_affected(), 2);
    let add_key = a
        .execute("ALTER TABLE attempts ADD UNIQUE (owner_id, request_id)")
        .await
        .expect_err("duplicates already exist");
    assert_eq!(number(&add_key), Some(1062));
    a.execute(
        "CREATE TABLE lab_total (
        owner_id INT PRIMARY KEY, value_now INT NOT NULL
    ) ENGINE=InnoDB",
    )
    .await?;
    a.execute(
        "CREATE TABLE lab_request (
        owner_id INT NOT NULL, request_id INT NOT NULL, delta INT NOT NULL, value_after INT,
        PRIMARY KEY (owner_id, request_id),
        FOREIGN KEY (owner_id) REFERENCES lab_total(owner_id)
    ) ENGINE=InnoDB",
    )
    .await?;
    a.execute("INSERT INTO lab_total VALUES (7,0),(8,0)")
        .await?;
    child_first(&mut a, &mut b).await?;
    let mut interrupted = a.begin().await?;
    interrupted
        .execute("INSERT INTO lab_request VALUES (7,42,1,NULL)")
        .await?;
    interrupted
        .execute("UPDATE lab_total SET value_now=value_now+1 WHERE owner_id=7")
        .await?;
    interrupted.rollback().await?;
    let rolled_back: (i32, i64) = sqlx::query_as(
        "SELECT value_now, (SELECT COUNT(*) FROM lab_request) FROM lab_total WHERE owner_id=7",
    )
    .fetch_one(&mut b)
    .await?;
    assert_eq!(rolled_back, (0, 0));

    let (one, two) = tokio::try_join!(apply(&mut a, 7, 42, 1), apply(&mut b, 7, 42, 1))?;
    use Outcome::{Applied, Conflict, Replayed};
    assert!(matches!(
        (&one, &two),
        (Applied(1), Replayed(1)) | (Replayed(1), Applied(1))
    ));
    assert_eq!(apply(&mut b, 7, 43, 5).await?, Applied(6));
    let replay = apply(&mut a, 7, 42, 1).await?;
    assert_eq!(replay, Replayed(1));
    let conflict = apply(&mut b, 7, 42, 9).await?;
    assert_eq!(conflict, Conflict);
    assert_eq!(apply(&mut a, 8, 42, 2).await?, Applied(2));
    let total: i32 = b
        .fetch_one("SELECT value_now FROM lab_total WHERE owner_id=7")
        .await?
        .try_get(0)?;
    let requests: i64 = b
        .fetch_one("SELECT COUNT(*) FROM lab_request WHERE owner_id=7")
        .await?
        .try_get(0)?;
    assert_eq!((total, requests), (6, 2));
    info!(
        ?rolled_back,
        ?one,
        ?two,
        ?replay,
        ?conflict,
        total,
        requests,
        "request history"
    );
    a.execute("DROP TABLE lab_request").await?;
    a.execute("DROP TABLE lab_total").await?;
    a.close().await?;
    b.close().await?;
    Ok(())
}
