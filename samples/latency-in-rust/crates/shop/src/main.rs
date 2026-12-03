//! Starts the shop: database server, recommendation service, and API.
//!
//! ```sh
//! cargo run --release -p shop -- --db-path /tmp/shop.db --port 8080
//! cargo run --release -p shop -- --db local --queries batched --parallel-reco 1 --reco-timeout-ms 30
//! ```
//!
//! Environment of the services: `--db remote|local` (remote), `--db-rtt-us` (1000),
//! `--reco-base-ms` (5), `--reco-slow-p` (0.01), `--reco-slow-ms` (200).
//! Improvements: `--queries naive|batched` (naive), `--parallel-reco 0|1` (0),
//! `--reco-timeout-ms` (0 = none), `--reco-hedge-ms` (0 = none).

use std::collections::HashMap;
use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use latency_measure::flag;
use shop::api::{self, AppState, Config, Queries};
use shop::data::ensure_database;
use shop::db::{self, Db};
use shop::reco::{self, RecoClient, RecoProfile};

fn optional_ms(name: &str) -> Result<Option<Duration>, Box<dyn Error>> {
    let ms: u64 = flag(name, 0)?;
    Ok((ms > 0).then(|| Duration::from_millis(ms)))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let db_path = PathBuf::from(flag(
        "db-path",
        std::env::temp_dir().join("shop.db").display().to_string(),
    )?);
    let port: u16 = flag("port", 8080)?;
    let db_mode: String = flag("db", String::from("remote"))?;
    let db_rtt = Duration::from_micros(flag("db-rtt-us", 1_000)?);
    let profile = RecoProfile {
        base: Duration::from_millis(flag("reco-base-ms", 5)?),
        slow_probability: flag("reco-slow-p", 0.01)?,
        slow: Duration::from_millis(flag("reco-slow-ms", 200)?),
    };
    let config = Config {
        queries: match flag("queries", String::from("naive"))?.as_str() {
            "naive" => Queries::Naive,
            "batched" => Queries::Batched,
            other => return Err(format!("--queries must be naive or batched, got {other}").into()),
        },
        parallel_reco: flag::<u8>("parallel-reco", 0)? == 1,
        reco_timeout: optional_ms("reco-timeout-ms")?,
        reco_hedge_after: optional_ms("reco-hedge-ms")?,
    };

    ensure_database(&db_path)?;
    let db = match db_mode.as_str() {
        "remote" => Db::remote(db::spawn_server(db_path.clone(), db_rtt)?),
        "local" => Db::local(&db_path, 8)?,
        other => return Err(format!("--db must be remote or local, got {other}").into()),
    };
    let reco_addr = reco::serve(profile).await?;
    let state = Arc::new(AppState {
        db,
        reco: RecoClient::new(reco_addr)?,
        views: Mutex::new(HashMap::new()),
        config,
    });
    let addr = api::serve(state, port).await?;
    println!(
        "shop ready on http://{addr} (db={db_mode}, db rtt {db_rtt:?}, reco {profile:?}, {config:?})"
    );
    tokio::signal::ctrl_c().await?;
    Ok(())
}
