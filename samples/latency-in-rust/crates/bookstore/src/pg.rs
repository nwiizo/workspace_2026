//! PostgreSQL connection pools and schema setup.
//!
//! Each statement goes through `prepare_cached`, so after the first use on a
//! connection a query costs one round trip to the database, not two.

use std::future::Future;
use std::time::Duration;

use deadpool_postgres::{Manager, ManagerConfig, Pool, RecyclingMethod};
use opentelemetry::trace::{FutureExt, TraceContextExt};
use tokio_postgres::types::ToSql;
use tokio_postgres::{NoTls, Row};

use crate::telemetry;

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("database pool: {0}")]
    Pool(#[from] deadpool_postgres::PoolError),
    #[error("database: {0}")]
    Query(#[from] tokio_postgres::Error),
    #[error("database setup: {0}")]
    Setup(String),
}

pub type Params<'a> = &'a [&'a (dyn ToSql + Sync)];

/// A pool of at most `size` connections. The password comes from `PGPASSWORD`
/// when set, so it stays out of command lines.
pub fn pool(conninfo: &str, size: usize) -> Result<Pool, DbError> {
    let mut config: tokio_postgres::Config = conninfo.parse()?;
    if let Ok(password) = std::env::var("PGPASSWORD") {
        config.password(password);
    }
    let manager = Manager::from_config(
        config,
        NoTls,
        ManagerConfig {
            recycling_method: RecyclingMethod::Fast,
        },
    );
    Pool::builder(manager)
        .max_size(size)
        .build()
        .map_err(|e| DbError::Setup(e.to_string()))
}

/// Waits up to two minutes for the database, which may start after the service.
pub async fn wait_ready(pool: &Pool) -> Result<(), DbError> {
    let mut attempt = 0;
    loop {
        match pool.get().await {
            Ok(_) => return Ok(()),
            Err(error) if attempt < 120 => {
                if attempt % 10 == 0 {
                    eprintln!("waiting for the database: {error}");
                }
                attempt += 1;
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
            Err(error) => return Err(error.into()),
        }
    }
}

pub async fn query(pool: &Pool, sql: &str, params: Params<'_>) -> Result<Vec<Row>, DbError> {
    traced(sql, async {
        let client = pool.get().await?;
        let statement = client.prepare_cached(sql).await?;
        Ok(client.query(&statement, params).await?)
    })
    .await
}

pub async fn query_opt(pool: &Pool, sql: &str, params: Params<'_>) -> Result<Option<Row>, DbError> {
    traced(sql, async {
        let client = pool.get().await?;
        let statement = client.prepare_cached(sql).await?;
        Ok(client.query_opt(&statement, params).await?)
    })
    .await
}

pub async fn execute(pool: &Pool, sql: &str, params: Params<'_>) -> Result<u64, DbError> {
    traced(sql, async {
        let client = pool.get().await?;
        let statement = client.prepare_cached(sql).await?;
        Ok(client.execute(&statement, params).await?)
    })
    .await
}

/// Whether a service's database accepts writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Primary,
    /// A read-only streaming replica: the tables arrive from the primary.
    Replica,
}

impl Role {
    /// From a service's `--replica` flag.
    pub fn from_flag(replica: bool) -> Self {
        if replica {
            Self::Replica
        } else {
            Self::Primary
        }
    }
}

/// On a primary, runs `setup` once per database: under an advisory lock, and
/// only while the table `marker` does not exist yet. `setup` must create
/// `marker` last. On a replica, waits up to ten minutes for `marker` to be
/// replicated instead.
pub async fn ensure(pool: &Pool, role: Role, marker: &str, setup: &str) -> Result<(), DbError> {
    // Any constant works as the key as long as every service uses the same one.
    const SETUP_LOCK: i64 = 0x626f_6f6b;
    if role == Role::Replica {
        return wait_for_table(pool, marker).await;
    }
    let client = pool.get().await?;
    client
        .query("SELECT pg_advisory_lock($1)", &[&SETUP_LOCK])
        .await?;
    let ready: bool = client
        .query_one("SELECT to_regclass($1) IS NOT NULL", &[&marker])
        .await?
        .get(0);
    let outcome = if ready {
        Ok(())
    } else {
        println!("creating and filling the tables of {marker}");
        // VACUUM cannot share a statement string with the setup. Running it
        // here leaves no cleanup of the bulk load for autovacuum to do while
        // a measurement runs.
        match client.batch_execute(setup).await {
            Ok(()) => client.batch_execute("VACUUM ANALYZE").await,
            Err(error) => Err(error),
        }
    };
    client
        .query("SELECT pg_advisory_unlock($1)", &[&SETUP_LOCK])
        .await?;
    Ok(outcome?)
}

async fn wait_for_table(pool: &Pool, marker: &str) -> Result<(), DbError> {
    for attempt in 0..1_200 {
        let ready: bool = query_one(pool, "SELECT to_regclass($1) IS NOT NULL", &[&marker])
            .await?
            .get(0);
        if ready {
            return Ok(());
        }
        if attempt % 20 == 0 {
            println!("waiting for {marker} to be replicated");
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    Err(DbError::Setup(format!(
        "{marker} was not replicated in time"
    )))
}

pub async fn query_one(pool: &Pool, sql: &str, params: Params<'_>) -> Result<Row, DbError> {
    traced(sql, async {
        let client = pool.get().await?;
        let statement = client.prepare_cached(sql).await?;
        Ok(client.query_one(&statement, params).await?)
    })
    .await
}

/// Runs `work` (taking a connection and running `sql`) inside a span when
/// tracing is on (step 1), so waiting for a free connection counts too.
async fn traced<T>(
    sql: &str,
    work: impl Future<Output = Result<T, DbError>>,
) -> Result<T, DbError> {
    if !telemetry::enabled() {
        return work.await;
    }
    let cx = telemetry::statement_span(sql);
    let result = work.with_context(cx.clone()).await;
    cx.span().end();
    result
}
