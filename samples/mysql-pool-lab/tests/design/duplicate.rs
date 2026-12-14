//! Two ordinary reads, then two attempts to process the same request.
use sqlx::{Connection, Executor, Row};
use tracing::info;

use super::{ID, Result, direct, number};

#[derive(Clone, Copy, Debug, PartialEq)]
enum Policy {
    SerialOnly,
    CommitOnDuplicate,
    RollbackOnDuplicate,
}

const CASES: [Policy; 3] = [
    Policy::SerialOnly,
    Policy::CommitOnDuplicate,
    Policy::RollbackOnDuplicate,
];

#[tokio::test]
#[ignore = "requires the lab MySQL service"]
async fn check_then_write() -> Result {
    super::enable_traces();
    for policy in CASES {
        run_case(policy).await?;
    }
    Ok(())
}

#[tracing::instrument]
async fn run_case(policy: Policy) -> sqlx::Result<(i32, i64)> {
    let mut observer = direct().await?;
    let mut a = direct().await?;
    let mut b = direct().await?;
    observer.execute(
        "CREATE TABLE lab_balance (owner_id INT PRIMARY KEY, amount INT NOT NULL) ENGINE=InnoDB",
    ).await?;
    observer
        .execute("INSERT INTO lab_balance (owner_id, amount) VALUES (7,0)")
        .await?;
    observer
        .execute(
            "CREATE TABLE lab_history (
            row_id BIGINT AUTO_INCREMENT PRIMARY KEY,
            owner_id INT NOT NULL, request_id INT NOT NULL
        ) ENGINE=InnoDB",
        )
        .await?;
    if policy != Policy::SerialOnly {
        observer
            .execute("ALTER TABLE lab_history ADD UNIQUE (owner_id, request_id)")
            .await?;
    }
    for conn in [&mut a, &mut b] {
        conn.execute("SET SESSION TRANSACTION ISOLATION LEVEL REPEATABLE READ")
            .await?;
    }
    let mut first = a.begin().await?;
    let mut second = b.begin().await?;
    let first_id: u64 = first.fetch_one(ID).await?.try_get(0)?;
    let second_id: u64 = second.fetch_one(ID).await?.try_get(0)?;
    assert_ne!(first_id, second_id);
    let lookup = "SELECT COUNT(*) FROM lab_history WHERE owner_id=7 AND request_id=42";
    let seen_a: i64 = first.fetch_one(lookup).await?.try_get(0)?;
    let seen_b: i64 = second.fetch_one(lookup).await?.try_get(0)?;
    info!(
        first_id,
        second_id, seen_a, seen_b, "both attempts checked history"
    );
    assert_eq!((seen_a, seen_b), (0, 0));

    // Fix the interleaving so that both pre-checks finish before the first charge.
    let add = "UPDATE lab_balance SET amount=amount+1 WHERE owner_id=7";
    let record = "INSERT INTO lab_history (owner_id, request_id) VALUES (7,42)";
    first.execute(add).await?;
    first.execute(record).await?;
    first.commit().await?;
    second.execute(add).await?;
    match second.execute(record).await {
        Ok(_) => {
            assert_eq!(policy, Policy::SerialOnly);
            second.commit().await?;
        }
        Err(e) if number(&e) == Some(1062) => {
            info!(mysql_error = 1062, "duplicate after balance update");
            match policy {
                Policy::CommitOnDuplicate => second.commit().await?,
                Policy::RollbackOnDuplicate => second.rollback().await?,
                Policy::SerialOnly => return Err(e),
            }
        }
        Err(e) => return Err(e),
    }
    let amount: i32 = observer
        .fetch_one("SELECT amount FROM lab_balance WHERE owner_id=7")
        .await?
        .try_get(0)?;
    let receipts: i64 = observer.fetch_one(lookup).await?.try_get(0)?;
    info!(
        amount,
        receipts, "committed state on independent connection"
    );
    let expected = match policy {
        Policy::SerialOnly => (2, 2),
        Policy::CommitOnDuplicate => (2, 1),
        Policy::RollbackOnDuplicate => (1, 1),
    };
    assert_eq!((amount, receipts), expected);
    observer
        .execute("DROP TABLE lab_history, lab_balance")
        .await?;
    a.close().await?;
    b.close().await?;
    observer.close().await?;
    Ok((amount, receipts))
}

#[cfg(feature = "telemetry")]
#[test]
#[ignore = "requires the telemetry profile and POOL_OTLP_PORT"]
fn observe_duplicates() -> Result {
    use crate::telemetry::{event, observe};
    use opentelemetry::trace::{TraceContextExt, Tracer};
    use opentelemetry::{Context, KeyValue};

    observe(|tracer, meter, logger| async move {
        let balances = meter.i64_gauge("lab_committed_amount").build();
        let rows = meter.i64_gauge("lab_receipts").build();
        let root = Context::new().with_span(tracer.start("Repeat request 42"));
        for policy in CASES {
            let label = format!("{policy:?}");
            let child = tracer.start_with_context(label.clone(), &root);
            let ctx = Context::new().with_span(child);
            let (amount, receipts) = run_case(policy).await?;
            let labels = [KeyValue::new("policy", label.clone())];
            balances.record(i64::from(amount), &labels);
            rows.record(receipts, &labels);
            ctx.span()
                .set_attribute(KeyValue::new("amount", i64::from(amount)));
            ctx.span()
                .set_attribute(KeyValue::new("receipts", receipts));
            event(
                &logger,
                &ctx,
                format!("{label} amount={amount} receipts={receipts}"),
            );
            ctx.span().end();
        }
        println!("trace_id={}", root.span().span_context().trace_id());
        root.span().end();
        Ok(())
    })
}
