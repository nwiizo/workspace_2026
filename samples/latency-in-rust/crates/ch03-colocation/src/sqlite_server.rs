//! The same SQLite query, run in-process or behind a loopback TCP socket.
//!
//! Listings 3.2 and 3.4 compare PostgreSQL with embedded SQLite, which
//! changes the database engine and the network hop at once. Keeping SQLite on
//! both sides isolates the hop. An optional delay before each reply stands in
//! for the round-trip time to a database further away.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use latency_measure::sleep_until;
use rusqlite::Connection;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;

/// The query of listings 3.2 and 3.4; it touches no table.
pub const HELLO_QUERY: &str = "SELECT 'hello world'";

/// Runs the hello query on an in-process connection.
pub fn query_local(connection: &Connection) -> rusqlite::Result<String> {
    connection.query_row(HELLO_QUERY, [], |row| row.get(0))
}

/// Starts a SQLite server on loopback that waits `delay` before each reply.
///
/// Each connection gets its own in-memory database and thread.
pub fn spawn(delay: Duration) -> io::Result<SocketAddr> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || serve(stream, delay));
        }
    });
    Ok(addr)
}

fn serve(mut stream: TcpStream, delay: Duration) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let connection = Connection::open_in_memory().map_err(io::Error::other)?;
    let mut request = [0u8; 1];
    loop {
        match stream.read_exact(&mut request) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error),
        }
        let started = Instant::now();
        let answer = query_local(&connection).map_err(io::Error::other)?;
        if !delay.is_zero() {
            sleep_until(started + delay);
        }
        let bytes = answer.as_bytes();
        let mut reply = Vec::with_capacity(4 + bytes.len());
        reply.extend_from_slice(&u32::try_from(bytes.len()).unwrap_or(u32::MAX).to_le_bytes());
        reply.extend_from_slice(bytes);
        stream.write_all(&reply)?;
    }
}

/// Async client with a small pool of reusable connections.
pub struct RemoteDb {
    addr: SocketAddr,
    idle: Mutex<Vec<tokio::net::TcpStream>>,
}

impl RemoteDb {
    pub fn new(addr: SocketAddr) -> Self {
        Self {
            addr,
            idle: Mutex::new(Vec::new()),
        }
    }

    /// Runs the hello query on the remote server.
    pub async fn query(&self) -> io::Result<String> {
        let pooled = self.idle.lock().await.pop();
        let mut stream = match pooled {
            Some(stream) => stream,
            None => {
                let stream = tokio::net::TcpStream::connect(self.addr).await?;
                stream.set_nodelay(true)?;
                stream
            }
        };
        stream.write_all(b"Q").await?;
        let mut len = [0u8; 4];
        stream.read_exact(&mut len).await?;
        let mut answer = vec![0u8; u32::from_le_bytes(len) as usize];
        stream.read_exact(&mut answer).await?;
        self.idle.lock().await.push(stream);
        String::from_utf8(answer).map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_query_returns_hello_world() {
        let connection = Connection::open_in_memory().expect("in-memory database opens");
        assert_eq!(query_local(&connection).expect("query runs"), "hello world");
    }

    #[test]
    fn remote_query_returns_the_same_answer_after_the_delay() {
        let addr = spawn(Duration::from_millis(5)).expect("server starts");
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("runtime builds");
        let db = RemoteDb::new(addr);
        let started = Instant::now();
        let answer = runtime.block_on(db.query()).expect("query succeeds");
        assert_eq!(answer, "hello world");
        assert!(started.elapsed() >= Duration::from_millis(5));
    }
}
