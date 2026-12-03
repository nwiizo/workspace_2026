//! A TCP relay that adds a fixed round-trip time, for links the cluster does
//! not have: customers in Tokyo reaching a store in us-east-1 (Latency 3.1,
//! about 150 ms; 3.2.1 puts most users 100 to 150 ms away), and databases on
//! separate hosts in the same region (about 1 ms).
//!
//! Every chunk is held for half the round-trip time in each direction. A new
//! connection also pays `setup_rtts` round trips before its first bytes
//! arrive, for the TCP handshake (and TLS, if counted). The relay works for
//! any protocol on TCP, HTTP and the PostgreSQL wire protocol alike. It
//! models delay only: no bandwidth limit, loss, or slow start.
//!
//! Each direction of each connection has a reader thread and a writer thread;
//! the writer waits with [`latency_measure::sleep_until`], which sleeps and
//! then spins for the last 200 µs. The first version waited on Tokio's timer,
//! which works in whole milliseconds: through its 1 ms link to PostgreSQL,
//! `SELECT 1` took a median 3.8 ms instead of about 1 ms (0.055 ms direct).

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use latency_measure::sleep_until;

#[derive(Debug, Clone, Copy)]
pub struct Link {
    pub rtt: Duration,
    pub setup_rtts: u32,
}

/// Listens on `listen` and relays each connection to `upstream` (a
/// `host:port`, resolved per connection) through `link`.
pub fn spawn(listen: SocketAddr, upstream: String, link: Link) -> io::Result<SocketAddr> {
    let listener = TcpListener::bind(listen)?;
    let addr = listener.local_addr()?;
    thread::spawn(move || {
        for client in listener.incoming() {
            let Ok(client) = client else {
                continue;
            };
            let upstream = upstream.clone();
            thread::spawn(move || {
                if let Err(error) = relay(client, &upstream, link) {
                    eprintln!("delay link to {upstream}: {error}");
                }
            });
        }
    });
    Ok(addr)
}

fn relay(client: TcpStream, upstream: &str, link: Link) -> io::Result<()> {
    let accepted = Instant::now();
    client.set_nodelay(true)?;
    let server = TcpStream::connect(upstream)?;
    server.set_nodelay(true)?;
    let one_way = link.rtt / 2;
    // The client cannot send its first bytes before the handshake completes.
    let first_send = accepted + link.rtt * link.setup_rtts;
    let up = pump(
        client.try_clone()?,
        server.try_clone()?,
        one_way,
        first_send,
    );
    let down = pump(server, client, one_way, accepted);
    for direction in up.into_iter().chain(down) {
        let _ = direction.join();
    }
    Ok(())
}

/// Copies `from` to `to`, delivering each chunk `one_way` after it was read
/// and never before `not_before + one_way`.
fn pump(
    mut from: TcpStream,
    mut to: TcpStream,
    one_way: Duration,
    not_before: Instant,
) -> [thread::JoinHandle<()>; 2] {
    let (sender, receiver) = mpsc::channel::<(Instant, Vec<u8>)>();
    let reader = thread::spawn(move || {
        let mut buffer = vec![0; 64 * 1024];
        while let Ok(n) = from.read(&mut buffer) {
            if n == 0 {
                break;
            }
            let arrives = Instant::now().max(not_before) + one_way;
            if sender.send((arrives, buffer[..n].to_vec())).is_err() {
                break;
            }
        }
    });
    let writer = thread::spawn(move || {
        for (arrives, bytes) in receiver {
            sleep_until(arrives);
            if to.write_all(&bytes).is_err() {
                return;
            }
        }
        let _ = to.shutdown(Shutdown::Write);
    });
    [reader, writer]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn echo_server() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                thread::spawn(move || {
                    let mut buffer = [0; 64];
                    while let Ok(n) = stream.read(&mut buffer) {
                        if n == 0 || stream.write_all(&buffer[..n]).is_err() {
                            break;
                        }
                    }
                });
            }
        });
        addr
    }

    fn connect(link: Link) -> TcpStream {
        let any = SocketAddr::from(([127, 0, 0, 1], 0));
        let addr = spawn(any, echo_server().to_string(), link).expect("link");
        let stream = TcpStream::connect(addr).expect("connect");
        stream.set_nodelay(true).expect("nodelay");
        stream
    }

    fn exchange(stream: &mut TcpStream) -> Duration {
        let mut reply = [0; 4];
        let started = Instant::now();
        stream.write_all(b"ping").expect("write");
        stream.read_exact(&mut reply).expect("read");
        assert_eq!(&reply, b"ping");
        started.elapsed()
    }

    #[test]
    fn new_connections_pay_the_handshake_then_one_rtt_per_exchange() {
        let mut stream = connect(Link {
            rtt: Duration::from_millis(40),
            setup_rtts: 1,
        });
        let first = exchange(&mut stream);
        assert!(first >= Duration::from_millis(80), "{first:?}");
        assert!(first < Duration::from_millis(110), "{first:?}");
        let second = exchange(&mut stream);
        assert!(second >= Duration::from_millis(40), "{second:?}");
        assert!(second < Duration::from_millis(70), "{second:?}");
    }

    #[test]
    fn a_one_millisecond_link_stays_close_to_one_millisecond() {
        let mut stream = connect(Link {
            rtt: Duration::from_millis(1),
            setup_rtts: 0,
        });
        let mut samples: Vec<Duration> = (0..50).map(|_| exchange(&mut stream)).collect();
        samples.sort();
        let median = samples[samples.len() / 2];
        assert!(median >= Duration::from_millis(1), "{median:?}");
        // A timer rounding to whole milliseconds would put the median near 2 ms.
        assert!(median < Duration::from_micros(1_500), "{median:?}");
    }
}
