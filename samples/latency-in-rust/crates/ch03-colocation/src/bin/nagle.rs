//! Nagle's algorithm and TCP_NODELAY (section 3.3.2) on loopback.
//!
//! The client sends each request as two small writes, a header and a body,
//! then waits for the reply. With Nagle's algorithm on, the second write may
//! wait until the first is acknowledged, and the receiver may delay that
//! acknowledgement. A single write, or TCP_NODELAY, avoids the wait.
//!
//! ```sh
//! cargo run --release -p ch03-colocation --bin nagle
//! ```

use std::error::Error;
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use latency_measure::{Summary, flag, format_duration};

#[derive(Debug, Clone, Copy)]
enum Pattern {
    /// Header and body written separately, then read the reply.
    TwoWrites,
    /// Header and body written with one call.
    OneWrite,
}

fn main() -> Result<(), Box<dyn Error>> {
    let requests: usize = flag("requests", 50)?;
    let addr = spawn_server()?;
    println!("{requests} request/reply exchanges per row on {addr}");
    println!(
        "{:<11} {:<12} {:>10} {:>10} {:>10}",
        "pattern", "TCP_NODELAY", "p50", "p99", "max"
    );
    for pattern in [Pattern::TwoWrites, Pattern::OneWrite] {
        for nodelay in [false, true] {
            let latencies = run(addr, pattern, nodelay, requests)?;
            let summary = Summary::from_samples(&latencies).ok_or("no samples")?;
            println!(
                "{:<11} {:<12} {:>10} {:>10} {:>10}",
                format!("{pattern:?}"),
                if nodelay { "on" } else { "off" },
                format_duration(summary.p50),
                format_duration(summary.p99),
                format_duration(summary.max),
            );
        }
    }
    Ok(())
}

/// Reads an 8-byte header and an 8-byte body, then replies with 8 bytes.
fn spawn_server() -> io::Result<std::net::SocketAddr> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || -> io::Result<()> {
                let mut stream = stream;
                let mut request = [0u8; 16];
                loop {
                    if stream.read_exact(&mut request).is_err() {
                        return Ok(());
                    }
                    stream.write_all(&request[..8])?;
                }
            });
        }
    });
    Ok(addr)
}

fn run(
    addr: std::net::SocketAddr,
    pattern: Pattern,
    nodelay: bool,
    requests: usize,
) -> io::Result<Vec<Duration>> {
    let mut stream = TcpStream::connect(addr)?;
    stream.set_nodelay(nodelay)?;
    let header = [1u8; 8];
    let body = [2u8; 8];
    let mut reply = [0u8; 8];
    let mut latencies = Vec::with_capacity(requests);
    for _ in 0..requests {
        let started = Instant::now();
        match pattern {
            Pattern::TwoWrites => {
                stream.write_all(&header)?;
                stream.write_all(&body)?;
            }
            Pattern::OneWrite => {
                let mut request = [0u8; 16];
                request[..8].copy_from_slice(&header);
                request[8..].copy_from_slice(&body);
                stream.write_all(&request)?;
            }
        }
        stream.read_exact(&mut reply)?;
        latencies.push(started.elapsed());
    }
    Ok(latencies)
}
