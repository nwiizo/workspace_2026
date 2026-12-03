//! The database: SQLite behind a TCP socket, standing in for a client-server
//! database on another host (the PostgreSQL side of Latency 3.5), or embedded
//! in the API process (the SQLite side).
//!
//! The remote protocol is one JSON line per statement, `{"sql": ..., "params": [...]}`,
//! answered with `{"rows": [[...]]}` or `{"error": ...}`. The server holds each
//! reply for a configured round-trip time to stand in for the network. Every
//! statement commits on its own, as with autocommit in a client library.

use std::io::{self, BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant};

use latency_measure::sleep_until;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufStream};

pub type Rows = Vec<Vec<Value>>;

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    #[error("database I/O failed")]
    Io(#[from] io::Error),
    #[error("SQLite: {0}")]
    Sqlite(String),
    #[error("protocol: {0}")]
    Protocol(String),
}

#[derive(Serialize, Deserialize)]
struct Request {
    sql: String,
    params: Vec<Value>,
}

#[derive(Serialize, Deserialize, Default)]
struct Reply {
    #[serde(default)]
    rows: Rows,
    #[serde(default)]
    error: Option<String>,
}

/// Runs one statement on `conn`: rows for queries, an empty result otherwise.
pub fn execute(conn: &Connection, sql: &str, params: &[Value]) -> Result<Rows, DbError> {
    let sqlite = |e: rusqlite::Error| DbError::Sqlite(e.to_string());
    let mut stmt = conn.prepare_cached(sql).map_err(sqlite)?;
    let bound: Vec<rusqlite::types::Value> = params.iter().map(to_sqlite).collect();
    let columns = stmt.column_count();
    if columns == 0 {
        stmt.execute(rusqlite::params_from_iter(bound))
            .map_err(sqlite)?;
        return Ok(Vec::new());
    }
    let mut rows = stmt
        .query(rusqlite::params_from_iter(bound))
        .map_err(sqlite)?;
    let mut out = Vec::new();
    while let Some(row) = rows.next().map_err(sqlite)? {
        let mut values = Vec::with_capacity(columns);
        for i in 0..columns {
            values.push(match row.get_ref(i).map_err(sqlite)? {
                ValueRef::Null => Value::Null,
                ValueRef::Integer(n) => Value::from(n),
                ValueRef::Real(f) => Value::from(f),
                ValueRef::Text(t) => Value::from(String::from_utf8_lossy(t).into_owned()),
                ValueRef::Blob(b) => Value::from(b.len()),
            });
        }
        out.push(values);
    }
    Ok(out)
}

fn to_sqlite(value: &Value) -> rusqlite::types::Value {
    use rusqlite::types::Value as V;
    match value {
        Value::Null => V::Null,
        Value::Bool(b) => V::Integer(i64::from(*b)),
        Value::Number(n) => n
            .as_i64()
            .map(V::Integer)
            .unwrap_or_else(|| V::Real(n.as_f64().unwrap_or(0.0))),
        Value::String(s) => V::Text(s.clone()),
        other => V::Text(other.to_string()),
    }
}

fn open(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
    conn.busy_timeout(Duration::from_secs(5))?;
    Ok(conn)
}

/// Starts the remote database server and returns its address.
pub fn spawn_server(path: PathBuf, rtt: Duration) -> io::Result<SocketAddr> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let path = path.clone();
            thread::spawn(move || serve(stream, &path, rtt));
        }
    });
    Ok(addr)
}

fn serve(stream: TcpStream, path: &Path, rtt: Duration) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let conn = open(path).map_err(io::Error::other)?;
    let mut writer = stream.try_clone()?;
    let mut lines = BufReader::new(stream);
    let mut line = String::new();
    loop {
        line.clear();
        if lines.read_line(&mut line)? == 0 {
            return Ok(());
        }
        let reply = match serde_json::from_str::<Request>(&line) {
            Ok(request) => match execute(&conn, &request.sql, &request.params) {
                Ok(rows) => Reply { rows, error: None },
                Err(error) => Reply {
                    rows: Vec::new(),
                    error: Some(error.to_string()),
                },
            },
            Err(error) => Reply {
                rows: Vec::new(),
                error: Some(error.to_string()),
            },
        };
        let mut bytes = serde_json::to_vec(&reply).map_err(io::Error::other)?;
        bytes.push(b'\n');
        sleep_until(Instant::now() + rtt);
        writer.write_all(&bytes)?;
    }
}

/// Takes an idle connection, looking from `start` onward, or waits for the one
/// at `start` when all are busy, as a connection pool hands out idle connections.
fn checkout(
    slots: &[Mutex<Connection>],
    start: usize,
) -> Result<MutexGuard<'_, Connection>, DbError> {
    let n = slots.len();
    let idle = (0..n).find_map(|k| slots[(start + k) % n].try_lock().ok());
    match idle {
        Some(conn) => Ok(conn),
        None => slots[start % n]
            .lock()
            .map_err(|_| DbError::Protocol("connection lock poisoned".into())),
    }
}

/// How embedded statements are called from async handlers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Calls {
    /// Lock a connection and run the statement on the calling task, as Listing
    /// 3.4 of Latency does. A slow statement or a wait for SQLite's write lock
    /// stops that runtime worker from running any other task.
    Inline,
    /// Run the statement on Tokio's blocking thread pool and await it.
    BlockingPool,
}

/// Where queries run.
pub enum Db {
    /// One TCP hop away, through a small pool of connections.
    Remote {
        addr: SocketAddr,
        idle: tokio::sync::Mutex<Vec<BufStream<tokio::net::TcpStream>>>,
    },
    /// In-process connections; each statement takes an idle one.
    Local {
        slots: Arc<[Mutex<Connection>]>,
        next: AtomicUsize,
        calls: Calls,
    },
}

impl Db {
    pub fn remote(addr: SocketAddr) -> Self {
        Self::Remote {
            addr,
            idle: tokio::sync::Mutex::new(Vec::new()),
        }
    }

    pub fn local(path: &Path, slots: usize, calls: Calls) -> Result<Self, DbError> {
        let slots = (0..slots.max(1))
            .map(|_| {
                open(path)
                    .map(Mutex::new)
                    .map_err(|e| DbError::Sqlite(e.to_string()))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self::Local {
            slots,
            next: AtomicUsize::new(0),
            calls,
        })
    }

    pub async fn query(&self, sql: &str, params: Vec<Value>) -> Result<Rows, DbError> {
        match self {
            Self::Local { slots, next, calls } => {
                let start = next.fetch_add(1, Ordering::Relaxed);
                match calls {
                    Calls::Inline => execute(&*checkout(slots, start)?, sql, &params),
                    Calls::BlockingPool => {
                        let slots = Arc::clone(slots);
                        let sql = sql.to_owned();
                        tokio::task::spawn_blocking(move || {
                            execute(&*checkout(&slots, start)?, &sql, &params)
                        })
                        .await
                        .map_err(|e| DbError::Protocol(e.to_string()))?
                    }
                }
            }
            Self::Remote { addr, idle } => {
                let pooled = idle.lock().await.pop();
                let mut stream = match pooled {
                    Some(stream) => stream,
                    None => {
                        let stream = tokio::net::TcpStream::connect(addr).await?;
                        stream.set_nodelay(true)?;
                        BufStream::new(stream)
                    }
                };
                let mut bytes = serde_json::to_vec(&Request {
                    sql: sql.to_owned(),
                    params,
                })
                .map_err(|e| DbError::Protocol(e.to_string()))?;
                bytes.push(b'\n');
                stream.write_all(&bytes).await?;
                stream.flush().await?;
                let mut line = String::new();
                stream.read_line(&mut line).await?;
                idle.lock().await.push(stream);
                let reply: Reply =
                    serde_json::from_str(&line).map_err(|e| DbError::Protocol(e.to_string()))?;
                match reply.error {
                    Some(error) => Err(DbError::Sqlite(error)),
                    None => Ok(reply.rows),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support;

    #[test]
    fn remote_and_local_return_the_same_rows() {
        let path = test_support::database();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let remote =
            Db::remote(spawn_server(path.clone(), Duration::from_millis(2)).expect("server"));
        let sql = "SELECT title, pages FROM books WHERE id = ?1";
        let started = Instant::now();
        let a = runtime
            .block_on(remote.query(sql, vec![Value::from(42)]))
            .expect("remote query");
        assert!(started.elapsed() >= Duration::from_millis(2));
        assert_eq!(a[0][0], Value::from("Book 42"));
        for calls in [Calls::Inline, Calls::BlockingPool] {
            let local = Db::local(&path, 2, calls).expect("local db");
            let b = runtime
                .block_on(local.query(sql, vec![Value::from(42)]))
                .expect("local query");
            assert_eq!(a, b, "{calls:?}");
        }
    }
}
