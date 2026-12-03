//! Starts the bookstore: database server, services, API, the order processing
//! engine, and the wide-area link customers reach the store through.
//!
//! ```sh
//! cargo run --release -p bookstore-monolith -- --db-path /tmp/bookstore.db --port 8080
//! cargo run --release -p bookstore-monolith -- --db local --queries batched --parallel 1
//! ```
//!
//! Where things run (the baseline is the store in us-east-1, Latency 3.1):
//! `--customer-rtt-ms` (150; 0 serves customers directly), `--setup-rtts` (1),
//! `--db remote|local|local-pool` (remote; local calls SQLite on the request task as Latency Listing 3.4 does, local-pool on the blocking thread pool), `--db-rtt-us` (1000).
//!
//! Services: `--reco-base-ms` (5), `--reco-slow-p` (0.01), `--reco-slow-ms` (200),
//! `--payment-base-ms` (20), `--payment-slow-p` (0.01), `--payment-slow-ms` (300),
//! `--warehouse-ms` (10), `--logistics-ms` (15). Engine: `--engine-every-ms` (200).
//!
//! Improvements: `--queries naive|batched` (naive), `--parallel 0|1` (0),
//! `--reco-timeout-ms` (0 = none), `--reco-hedge-ms` (0 = none).

use std::collections::HashMap;
use std::error::Error;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bookstore_monolith::api::{self, AppState, Config, Queries};
use bookstore_monolith::catalog::{StoreClock, ensure_database};
use bookstore_monolith::db::{self, Calls, Db};
use bookstore_monolith::services::{self, Profile, Profiles, Services};
use bookstore_monolith::{engine, wan};
use latency_measure::flag;

fn ms(name: &str, default: u64) -> Result<Duration, Box<dyn Error>> {
    Ok(Duration::from_millis(flag(name, default)?))
}

fn optional_ms(name: &str) -> Result<Option<Duration>, Box<dyn Error>> {
    let value = ms(name, 0)?;
    Ok((!value.is_zero()).then_some(value))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let db_path = PathBuf::from(flag(
        "db-path",
        std::env::temp_dir()
            .join("bookstore.db")
            .display()
            .to_string(),
    )?);
    let port: u16 = flag("port", 8080)?;
    let customer_rtt = ms("customer-rtt-ms", 150)?;
    let setup_rtts: u32 = flag("setup-rtts", 1)?;
    let db_mode: String = flag("db", String::from("remote"))?;
    let db_rtt = Duration::from_micros(flag("db-rtt-us", 1_000)?);
    let profiles = Profiles {
        recommendations: Profile {
            base: ms("reco-base-ms", 5)?,
            slow_probability: flag("reco-slow-p", 0.01)?,
            slow: ms("reco-slow-ms", 200)?,
        },
        payments: Profile {
            base: ms("payment-base-ms", 20)?,
            slow_probability: flag("payment-slow-p", 0.01)?,
            slow: ms("payment-slow-ms", 300)?,
        },
        warehouse: Profile::steady(ms("warehouse-ms", 10)?),
        logistics: Profile::steady(ms("logistics-ms", 15)?),
    };
    let engine_every = ms("engine-every-ms", 200)?;
    let config = Config {
        queries: match flag("queries", String::from("naive"))?.as_str() {
            "naive" => Queries::Naive,
            "batched" => Queries::Batched,
            other => return Err(format!("--queries must be naive or batched, got {other}").into()),
        },
        parallel: flag::<u8>("parallel", 0)? == 1,
        reco_timeout: optional_ms("reco-timeout-ms")?,
        reco_hedge_after: optional_ms("reco-hedge-ms")?,
    };

    ensure_database(&db_path)?;
    let db = match db_mode.as_str() {
        "remote" => Db::remote(db::spawn_server(db_path.clone(), db_rtt)?),
        "local" => Db::local(&db_path, 8, Calls::Inline)?,
        "local-pool" => Db::local(&db_path, 8, Calls::BlockingPool)?,
        other => {
            return Err(format!("--db must be remote, local, or local-pool, got {other}").into());
        }
    };
    let state = Arc::new(AppState {
        db,
        services: Services::new(services::serve(profiles).await?)?,
        views: Mutex::new(HashMap::new()),
        clock: StoreClock::start(),
        config,
    });
    engine::spawn(state.clone(), engine_every);

    let public = SocketAddr::from(([127, 0, 0, 1], port));
    let addr = if customer_rtt.is_zero() {
        api::serve(state, public).await?
    } else {
        let internal = api::serve(state, SocketAddr::from(([127, 0, 0, 1], 0))).await?;
        let link = wan::Link {
            rtt: customer_rtt,
            setup_rtts,
        };
        wan::spawn(public, internal, link).await?
    };
    println!(
        "bookstore ready on http://{addr} (customer rtt {customer_rtt:?}, db={db_mode} rtt {db_rtt:?}, {config:?}, {profiles:?})"
    );
    tokio::signal::ctrl_c().await?;
    Ok(())
}
