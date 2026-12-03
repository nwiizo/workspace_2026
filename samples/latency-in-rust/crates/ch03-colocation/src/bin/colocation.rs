//! A REST endpoint answering from in-process SQLite or from SQLite one TCP hop
//! away (section 3.5), measured with an open-loop client.
//!
//! `/local?n=N` runs the hello query N times on an in-process connection.
//! `/remote?delay=D&n=N` runs it N times, one after another, on a SQLite server
//! that waits D ms before each reply to stand in for a more distant database.
//!
//! ```sh
//! cargo run --release -p ch03-colocation --bin colocation
//! ```

use std::collections::HashMap;
use std::error::Error;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use ch03_colocation::sqlite_server::{self, RemoteDb, query_local};
use latency_measure::{Summary, flag, format_duration, sleep_until};
use rusqlite::Connection;
use serde::Deserialize;

const DELAYS_MS: [u64; 2] = [0, 1];
/// An attempt whose pacing thread fell further behind than this is repeated.
const MAX_GENERATOR_LAG: Duration = Duration::from_millis(1);
const MAX_ATTEMPTS: usize = 3;

struct AppState {
    local: Mutex<Connection>,
    remote: HashMap<u64, RemoteDb>,
}

#[derive(Deserialize)]
struct Params {
    n: Option<u32>,
    delay: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
enum ClientMode {
    /// One shared client; connections are kept alive and reused.
    Reuse,
    /// A new client, and so a new TCP connection, per request (listing 3.5).
    NewPerRequest,
}

fn main() -> Result<(), Box<dyn Error>> {
    let requests: u32 = flag("requests", 500)?;
    let interval = Duration::from_millis(flag("interval-ms", 2)?);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;

    let mut remote = HashMap::new();
    for delay in DELAYS_MS {
        remote.insert(
            delay,
            RemoteDb::new(sqlite_server::spawn(Duration::from_millis(delay))?),
        );
    }
    let state = Arc::new(AppState {
        local: Mutex::new(Connection::open_in_memory()?),
        remote,
    });
    let addr = runtime.block_on(start_api(state))?;

    println!(
        "{requests} requests per row, one every {}, latency from the intended send time",
        format_duration(interval)
    );
    println!(
        "{:<26} {:<16} {:>9} {:>9} {:>9} {:>9} {:>10}",
        "endpoint", "client", "p50", "p90", "p99", "max", "lag max"
    );
    let mut rows: Vec<(String, ClientMode)> = Vec::new();
    for n in [1, 5] {
        rows.push((format!("/local?n={n}"), ClientMode::Reuse));
        for delay in DELAYS_MS {
            rows.push((format!("/remote?delay={delay}&n={n}"), ClientMode::Reuse));
        }
    }
    rows.push(("/local?n=1".to_owned(), ClientMode::NewPerRequest));
    rows.push(("/remote?delay=0&n=1".to_owned(), ClientMode::NewPerRequest));

    for (path, mode) in rows {
        let url = format!("http://{addr}{path}");
        // The load generator shares the machine with the server. When the
        // pacing thread itself falls behind, the attempt measured the machine
        // stalling rather than the endpoint, so it is discarded and repeated.
        let mut discarded = Vec::new();
        let (latencies, lag_max) = loop {
            let (latencies, lags) = open_loop(&runtime, &url, mode, requests, interval)?;
            let lag_max = lags.iter().max().copied().unwrap_or_default();
            if lag_max <= MAX_GENERATOR_LAG || discarded.len() + 1 >= MAX_ATTEMPTS {
                break (latencies, lag_max);
            }
            discarded.push(format_duration(lag_max));
        };
        let summary = Summary::from_samples(&latencies).ok_or("no samples")?;
        println!(
            "{path:<26} {:<16} {:>9} {:>9} {:>9} {:>9} {:>10}{}",
            format!("{mode:?}"),
            format_duration(summary.p50),
            format_duration(summary.p90),
            format_duration(summary.p99),
            format_duration(summary.max),
            format_duration(lag_max),
            if discarded.is_empty() {
                String::new()
            } else {
                format!(
                    "  (discarded attempts with lag max {})",
                    discarded.join(", ")
                )
            },
        );
    }
    Ok(())
}

async fn start_api(state: Arc<AppState>) -> std::io::Result<SocketAddr> {
    let app = Router::new()
        .route("/local", get(local))
        .route("/remote", get(remote))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok(addr)
}

async fn local(
    State(state): State<Arc<AppState>>,
    Query(params): Query<Params>,
) -> Result<String, (StatusCode, String)> {
    let connection = state
        .local
        .lock()
        .map_err(|_| internal("local connection lock poisoned"))?;
    let mut answer = String::new();
    for _ in 0..params.n.unwrap_or(1) {
        answer = query_local(&connection).map_err(|error| internal(&error.to_string()))?;
    }
    Ok(answer)
}

async fn remote(
    State(state): State<Arc<AppState>>,
    Query(params): Query<Params>,
) -> Result<String, (StatusCode, String)> {
    let db = state
        .remote
        .get(&params.delay.unwrap_or(0))
        .ok_or_else(|| internal("no server with that delay"))?;
    let mut answer = String::new();
    for _ in 0..params.n.unwrap_or(1) {
        answer = db
            .query()
            .await
            .map_err(|error| internal(&error.to_string()))?;
    }
    Ok(answer)
}

fn internal(message: &str) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, message.to_owned())
}

/// Sends `count` GET requests every `interval` from a pacing thread and
/// returns each latency measured from its intended send time, plus how late
/// the pacing thread handed each request to the runtime.
fn open_loop(
    runtime: &tokio::runtime::Runtime,
    url: &str,
    mode: ClientMode,
    count: u32,
    interval: Duration,
) -> Result<(Vec<Duration>, Vec<Duration>), Box<dyn Error>> {
    let shared = reqwest::Client::builder().no_proxy().build()?;
    let (sender, receiver) = mpsc::channel::<Result<Duration, String>>();
    let start = Instant::now() + Duration::from_millis(5);
    let mut lags = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
    for index in 0..count {
        let intended = start + interval * index;
        sleep_until(intended);
        lags.push(intended.elapsed());
        let sender = sender.clone();
        let url = url.to_owned();
        let client = match mode {
            ClientMode::Reuse => shared.clone(),
            ClientMode::NewPerRequest => reqwest::Client::builder().no_proxy().build()?,
        };
        runtime.spawn(async move {
            let outcome = match client.get(&url).send().await {
                Ok(response) if response.status().is_success() => match response.text().await {
                    Ok(_) => Ok(intended.elapsed()),
                    Err(error) => Err(error.to_string()),
                },
                Ok(response) => Err(format!("HTTP {}", response.status())),
                Err(error) => Err(error.to_string()),
            };
            let _ = sender.send(outcome);
        });
    }
    drop(sender);
    let latencies = receiver
        .iter()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|error| format!("request failed: {error}"))?;
    Ok((latencies, lags))
}
