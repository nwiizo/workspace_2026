mod design;
mod failures;
mod queue;
#[cfg(feature = "telemetry")]
mod telemetry;

use std::collections::HashSet;
use std::sync::atomic::Ordering::Relaxed;
use std::time::{Duration, Instant};

use mysql::prelude::Queryable as _;
use mysql_async::prelude::Queryable as _;
use sqlx::mysql::MySqlPoolOptions;
use sqlx::{Executor, Row};
use tokio::time::{sleep, timeout};
use tracing::{Instrument, info, info_span};
use tracing_subscriber::fmt::format::FmtSpan;

type Result = std::result::Result<(), Box<dyn std::error::Error>>;
const ID: &str = "SELECT CAST(CONNECTION_ID() AS UNSIGNED)";
const MARK: &str = "SET @pool_marker = 1";
const VISIBLE: &str = "SELECT CAST(@pool_marker IS NOT NULL AS UNSIGNED)";
const WIDTH: usize = 16;
const ROUNDS: usize = 100;

fn url(port_name: &str) -> String {
    let port: u16 = std::env::var(port_name)
        .expect("missing lab port")
        .parse()
        .expect("invalid port");
    let password = std::env::var("POOL_PASSWORD").expect("missing lab password");
    format!("mysql://pool_lab:{password}@127.0.0.1:{port}/pool_lab")
}

async fn wait_until(ready: impl Fn() -> bool) {
    timeout(Duration::from_secs(5), async {
        while !ready() {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("pool did not finish recycling connections");
}

fn async_pool(port: &str, options: mysql_async::PoolOpts) -> mysql_async::Pool {
    async_pool_with_ttl(port, options, None)
}

fn async_pool_with_ttl(
    port: &str,
    options: mysql_async::PoolOpts,
    ttl: Option<Duration>,
) -> mysql_async::Pool {
    let opts = mysql_async::Opts::from_url(&url(port)).expect("lab URL");
    mysql_async::Pool::new(
        mysql_async::OptsBuilder::from_opts(opts)
            .prefer_socket(false)
            .conn_ttl(ttl)
            .pool_opts(options),
    )
}

#[derive(Default)]
struct Samples {
    ids: HashSet<u64>,
    acquire: Vec<Duration>,
    query: Vec<Duration>,
}

impl Samples {
    fn record(&mut self, id: u64, start: Instant, acquired: Instant) {
        self.query.push(acquired.elapsed());
        self.acquire.push(acquired - start);
        self.ids.insert(id);
    }

    fn report(mut self, name: &str, expected: usize) {
        for (phase, samples) in [("acquire", &mut self.acquire), ("query", &mut self.query)] {
            samples.sort_unstable();
            let n = samples.len();
            assert_eq!(n, WIDTH * ROUNDS);
            let percentile = |p: usize| samples[(n * p).div_ceil(100) - 1].as_micros();
            println!(
                "{name} {phase} calls={n} ids={} p50_us={} p95_us={} p99_us={}",
                self.ids.len(),
                percentile(50),
                percentile(95),
                percentile(99)
            );
        }
        assert_eq!(self.ids.len(), expected);
    }
}

async fn borrow_and_return(
    pool: &mysql_async::Pool,
    samples: &mut Samples,
    round: usize,
) -> Result {
    let metrics = pool.metrics();
    let mut held = Vec::new();
    for _ in 0..WIDTH {
        let start = Instant::now();
        let mut conn = pool.get_conn().await?;
        let acquired = Instant::now();
        let id = conn.query_first(ID).await?.expect("connection id");
        samples.record(id, start, acquired);
        held.push(conn);
    }
    drop(held);
    wait_until(|| {
        metrics.connection_returned_to_pool.load(Relaxed)
            + metrics.discarded_superfluous_connection.load(Relaxed)
            == round * WIDTH
    })
    .await;
    Ok(())
}

async fn async_bursts(ttl: Duration, excess: usize) -> Result {
    let opts = mysql_async::PoolOpts::default().with_inactive_connection_ttl(ttl);
    let pool = async_pool("DB_PORT", opts);
    let metrics = pool.metrics();
    let mut samples = Samples::default();
    for round in 1..=ROUNDS {
        borrow_and_return(&pool, &mut samples, round).await?;
    }
    let discarded = metrics.discarded_superfluous_connection.load(Relaxed);
    println!(
        "ttl={ttl:?} discarded={discarded} reset={} idle={}",
        metrics.resetting_connection.load(Relaxed),
        metrics.connections_in_pool.load(Relaxed)
    );
    assert_eq!(discarded, ROUNDS * excess);
    pool.disconnect().await?;
    samples.report(
        &format!("mysql_async/{ttl:?}"),
        WIDTH + (ROUNDS - 1) * excess,
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires the lab Compose services"]
async fn async_idle_limit() -> Result {
    async_bursts(Duration::ZERO, WIDTH - 10).await?;
    async_bursts(Duration::from_secs(30), 0).await
}

#[test]
#[ignore = "requires the lab Compose services"]
fn sync_bursts() -> Result {
    let pool = mysql::Pool::new(mysql::Opts::from_url(&url("DB_PORT"))?)?;
    let mut samples = Samples::default();
    for _ in 0..ROUNDS {
        let mut held = Vec::new();
        for _ in 0..WIDTH {
            let start = Instant::now();
            let mut conn = pool.get_conn()?;
            let acquired = Instant::now();
            let id = conn.query_first(ID)?.expect("connection id");
            samples.record(id, start, acquired);
            held.push(conn);
        }
    }
    samples.report("mysql", WIDTH);
    Ok(())
}

#[tokio::test]
#[ignore = "requires the lab Compose services"]
async fn sqlx_bursts() -> Result {
    let pool = MySqlPoolOptions::new()
        .max_connections(WIDTH as u32)
        .connect_lazy(&url("DB_PORT"))?;
    let mut samples = Samples::default();
    for _ in 0..ROUNDS {
        let mut held = Vec::new();
        for _ in 0..WIDTH {
            let start = Instant::now();
            let mut conn = pool.acquire().await?;
            let acquired = Instant::now();
            let id = conn.fetch_one(ID).await?.try_get(0)?;
            samples.record(id, start, acquired);
            held.push(conn);
        }
        drop(held);
        wait_until(|| pool.num_idle() == WIDTH).await;
    }
    pool.close().await;
    samples.report("sqlx", WIDTH);
    Ok(())
}

fn enable_traces() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(|| {
        tracing_subscriber::fmt()
            .with_ansi(false)
            .with_span_events(FmtSpan::CLOSE)
            .with_writer(std::io::stderr)
            .init()
    });
}

#[tracing::instrument(name = "request", skip(pool))]
async fn sqlx_request(pool: &sqlx::MySqlPool, phase: &str) -> sqlx::Result<u64> {
    let start = Instant::now();
    let mut conn = pool.acquire().instrument(info_span!("acquire")).await?;
    let acquired = Instant::now();
    let id: u64 = conn
        .fetch_one(ID)
        .instrument(info_span!("query"))
        .await?
        .try_get(0)?;
    info!(
        id,
        acquire_us = (acquired - start).as_micros(),
        query_us = acquired.elapsed().as_micros()
    );
    Ok(id)
}

#[tracing::instrument]
async fn sqlx_minute(port: &str, idle_secs: u64, expected_idle: usize) -> Result {
    let pool = MySqlPoolOptions::new()
        .max_connections(1)
        .idle_timeout(Duration::from_secs(idle_secs))
        .connect(&url(port))
        .await?;
    // Return just after maintenance starts, not at the 55-second scan boundary.
    sleep(Duration::from_secs(1)).await;
    let first = sqlx_request(&pool, "warm").await?;
    wait_until(|| pool.num_idle() == 1).await;
    sleep(Duration::from_secs(62)).await;
    info!(
        size = pool.size(),
        idle = pool.num_idle(),
        "before reacquiring"
    );
    assert_eq!(pool.num_idle(), expected_idle);
    let next = sqlx_request(&pool, "after_62s").await?;
    assert_ne!(first, next);
    pool.close().await;
    Ok(())
}

#[tracing::instrument]
async fn async_minute(min: Option<usize>) -> Result {
    let pool = if let Some(min) = min {
        let opts = mysql_async::PoolOpts::default()
            .with_constraints(mysql_async::PoolConstraints::new(min, 100).expect("valid bounds"))
            .with_inactive_connection_ttl(Duration::from_secs(30))
            .with_ttl_check_interval(Duration::from_secs(2));
        async_pool_with_ttl("MINUTE_PORT", opts, Some(Duration::from_secs(50)))
    } else {
        async_pool("MINUTE_PORT", mysql_async::PoolOpts::default())
    };
    let metrics = pool.metrics();
    let mut conn = pool.get_conn().await?;
    let first: u64 = conn.query_first(ID).await?.expect("connection id");
    drop(conn);
    wait_until(|| metrics.connections_in_pool.load(Relaxed) == 1).await;
    sleep(Duration::from_secs(62)).await;
    let idle = metrics.connections_in_pool.load(Relaxed);
    let start = Instant::now();
    let mut conn = pool.get_conn().instrument(info_span!("acquire")).await?;
    let acquired = Instant::now();
    let next: u64 = conn
        .query_first(ID)
        .instrument(info_span!("query"))
        .await?
        .expect("connection id");
    info!(
        first,
        next,
        idle,
        acquire_us = (acquired - start).as_micros(),
        query_us = acquired.elapsed().as_micros(),
        expired = metrics.discarded_expired_connection.load(Relaxed)
    );
    // The periodic idle check only removes connections above the lower bound.
    // conn_ttl is also checked when borrowing, even below that bound.
    assert_eq!(idle, usize::from(min != Some(0)));
    assert_ne!(first, next);
    drop(conn);
    pool.disconnect().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires only the lab MySQL service and takes 63 seconds"]
async fn minute() -> Result {
    enable_traces();
    tokio::try_join!(sqlx_minute("DB_PORT", 55, 1), sqlx_minute("DB_PORT", 20, 0))?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the lab MySQL and proxy services and takes 63 seconds"]
async fn proxy_minute() -> Result {
    enable_traces();
    tokio::try_join!(
        sqlx_minute("MINUTE_PORT", 55, 1),
        sqlx_minute("MINUTE_PORT", 20, 0),
        async_minute(None),
        async_minute(Some(10)),
        async_minute(Some(0))
    )?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the lab Compose services"]
async fn partial_idle() -> Result {
    let fifo = MySqlPoolOptions::new()
        .max_connections(4)
        .connect_lazy(&url("PROXY_PORT"))?;
    let lifo = async_pool("PROXY_PORT", mysql_async::PoolOpts::default());
    let metrics = lifo.metrics();
    let mut before = [HashSet::new(), HashSet::new()];
    let mut low = [HashSet::new(), HashSet::new()];
    let mut after = [HashSet::new(), HashSet::new()];
    for (phase, width, rounds) in [(&mut before, 4, 1), (&mut low, 1, 10), (&mut after, 4, 1)] {
        for _ in 0..rounds {
            let mut held = Vec::new();
            for _ in 0..width {
                let mut a = fifo.acquire().await?;
                let mut b = lifo.get_conn().await?;
                phase[0].insert(a.fetch_one(ID).await?.try_get::<u64, _>(0)?);
                phase[1].insert(b.query_first::<u64, _>(ID).await?.expect("connection id"));
                held.push((a, b));
            }
            drop(held);
            wait_until(|| fifo.num_idle() == 4 && metrics.connections_in_pool.load(Relaxed) == 4)
                .await;
            if width == 1 {
                sleep(Duration::from_millis(400)).await;
            }
        }
    }
    println!(
        "partial idle [sqlx, mysql_async] before={before:?} low={low:?} after={after:?} create_failed={}",
        metrics.create_failed.load(Relaxed)
    );
    assert_eq!(before[0], low[0]);
    assert_eq!(before[0], after[0]);
    assert_eq!(low[1].len(), 1);
    assert_eq!(before[1].intersection(&after[1]).count(), 1);
    assert!(low[1].is_subset(&before[1]) && low[1].is_subset(&after[1]));
    fifo.close().await;
    lifo.disconnect().await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the lab Compose services"]
async fn sqlx_unchecked() -> Result {
    enable_traces();
    let pool = MySqlPoolOptions::new()
        .max_connections(1)
        .test_before_acquire(false)
        .connect_lazy(&url("PROXY_PORT"))?;
    sqlx_request(&pool, "initial").await?;
    wait_until(|| pool.num_idle() == 1).await;
    sleep(Duration::from_secs(4)).await;
    let mut conn = pool.acquire().await?;
    let err = conn
        .fetch_one(ID)
        .await
        .expect_err("stale socket should reach the query");
    info!(%err, "acquired unchecked connection, query failed");
    assert!(matches!(err, sqlx::Error::Io(_)));
    drop(conn);
    pool.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the lab Compose services"]
async fn sqlx_wait() -> Result {
    let pool = MySqlPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_millis(100))
        .connect_lazy(&url("DB_PORT"))?;
    let mut held = pool.acquire().await?;
    let id: u64 = held.fetch_one(ID).await?.try_get(0)?;
    let start = Instant::now();
    let err = pool.acquire().await.expect_err("no free connections");
    println!(
        "sqlx wait={:?} size={} idle={} error={err:?}",
        start.elapsed(),
        pool.size(),
        pool.num_idle()
    );
    assert!(matches!(err, sqlx::Error::PoolTimedOut));
    drop(held);
    let next: u64 = pool.fetch_one(ID).await?.try_get(0)?;
    assert_eq!(id, next);
    pool.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires the lab Compose services"]
async fn session_state() -> Result {
    let sqlx = MySqlPoolOptions::new()
        .max_connections(1)
        .connect_lazy(&url("DB_PORT"))?;
    let mut a = sqlx.acquire().await?;
    let id: u64 = a.fetch_one(ID).await?.try_get(0)?;
    a.execute(MARK).await?;
    drop(a);
    let mut a = sqlx.acquire().await?;
    assert_eq!(id, a.fetch_one(ID).await?.try_get::<u64, _>(0)?);
    let visible: u64 = a.fetch_one(VISIBLE).await?.try_get(0)?;
    println!("sqlx id={id} session_visible={visible}");
    assert_eq!(visible, 1);
    drop(a);
    sqlx.close().await;

    let pool = async_pool("DB_PORT", mysql_async::PoolOpts::default());
    let mut b = pool.get_conn().await?;
    let id = b.id();
    b.query_drop(MARK).await?;
    drop(b);
    wait_until(|| pool.metrics().connections_in_pool.load(Relaxed) == 1).await;
    let mut b = pool.get_conn().await?;
    assert_eq!(id, b.id());
    let visible: u64 = b.query_first(VISIBLE).await?.expect("session marker");
    println!("mysql_async id={id} session_visible={visible}");
    assert_eq!(visible, 0);
    drop(b);
    pool.disconnect().await?;
    Ok(())
}

#[test]
#[ignore = "requires the lab Compose services"]
fn sync_session_and_idle() -> Result {
    let dsn = format!(
        "{}?pool_min=1&pool_max=1&prefer_socket=false",
        url("PROXY_PORT")
    );
    let pool = mysql::Pool::new(mysql::Opts::from_url(&dsn)?)?;
    let mut conn = pool.get_conn()?;
    let id = conn.connection_id();
    conn.query_drop(MARK)?;
    drop(conn);
    let mut conn = pool.get_conn()?;
    assert_eq!(id, conn.connection_id());
    let visible: u64 = conn.query_first(VISIBLE)?.expect("session marker");
    println!("mysql id={id} session_visible={visible}");
    assert_eq!(visible, 0);
    drop(conn);
    std::thread::sleep(Duration::from_secs(4));
    let start = Instant::now();
    let mut conn = pool.get_conn()?;
    let elapsed = start.elapsed();
    let next: u32 = conn.query_first(ID)?.expect("connection id");
    println!("mysql after_idle id={next} acquire={elapsed:?}");
    assert_ne!(id, next);
    Ok(())
}
