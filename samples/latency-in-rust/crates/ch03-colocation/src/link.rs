//! Fetching `count` resources of `size` bytes over a link with a round-trip
//! time and a bandwidth shared by every connection.
//!
//! The emulated link runs on loopback. The server waits one round-trip time
//! before answering each request, then sends the payload in chunks, and every
//! chunk reserves time on one shared timeline, so parallel connections split
//! the bandwidth instead of each getting all of it. TCP slow start, loss, and
//! handshakes are not modeled.

use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use latency_measure::sleep_until;

const CHUNK_BYTES: usize = 4 * 1024;

/// Round-trip time and shared bandwidth of an emulated link.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Link {
    pub rtt: Duration,
    pub bytes_per_sec: f64,
}

impl Link {
    pub fn megabits(rtt_ms: u64, megabits_per_sec: f64) -> Self {
        Self {
            rtt: Duration::from_millis(rtt_ms),
            bytes_per_sec: megabits_per_sec * 1e6 / 8.0,
        }
    }

    fn transfer(&self, bytes: usize) -> Duration {
        Duration::from_secs_f64(bytes as f64 / self.bytes_per_sec)
    }
}

/// How a client fetches the resources.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fetch {
    /// One connection, one request after another.
    Sequential,
    /// One connection per resource, all at once.
    Parallel,
    /// One request whose response carries every resource.
    Bundled,
}

impl Fetch {
    pub const ALL: [Self; 3] = [Self::Sequential, Self::Parallel, Self::Bundled];
}

/// Time to fetch everything if the link behaved exactly as modeled.
pub fn predicted(link: Link, fetch: Fetch, count: u32, size: usize) -> Duration {
    let all_bytes = link.transfer(size) * count;
    match fetch {
        Fetch::Sequential => (link.rtt + link.transfer(size)) * count,
        Fetch::Parallel | Fetch::Bundled => link.rtt + all_bytes,
    }
}

/// Starts an emulated server for `link` and returns its address.
pub fn spawn_server(link: Link) -> io::Result<SocketAddr> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let timeline = Arc::new(Mutex::new(Instant::now()));
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let timeline = Arc::clone(&timeline);
            thread::spawn(move || serve(stream, link, &timeline));
        }
    });
    Ok(addr)
}

fn serve(mut stream: TcpStream, link: Link, timeline: &Mutex<Instant>) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let chunk = [0u8; CHUNK_BYTES];
    let mut request = [0u8; 8];
    loop {
        match stream.read_exact(&mut request) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error),
        }
        let total = u64::from_le_bytes(request) as usize;
        sleep_until(Instant::now() + link.rtt);
        let mut sent = 0;
        while sent < total {
            let len = CHUNK_BYTES.min(total - sent);
            let done = reserve(timeline, link.transfer(len));
            sleep_until(done);
            stream.write_all(&chunk[..len])?;
            sent += len;
        }
    }
}

/// Reserves `duration` on the shared link and returns when the chunk finishes.
fn reserve(timeline: &Mutex<Instant>, duration: Duration) -> Instant {
    let mut next_free = timeline
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let start = (*next_free).max(Instant::now());
    *next_free = start + duration;
    *next_free
}

fn request(stream: &mut TcpStream, bytes: usize) -> io::Result<()> {
    stream.write_all(&(bytes as u64).to_le_bytes())?;
    let mut buffer = vec![0u8; bytes];
    stream.read_exact(&mut buffer)
}

fn connect(addr: SocketAddr) -> io::Result<TcpStream> {
    let stream = TcpStream::connect(addr)?;
    stream.set_nodelay(true)?;
    Ok(stream)
}

/// Fetches `count` resources of `size` bytes and returns the elapsed time.
///
/// Connections are opened before the clock starts, so only request round
/// trips and transfer time are measured.
pub fn fetch(addr: SocketAddr, fetch: Fetch, count: u32, size: usize) -> io::Result<Duration> {
    match fetch {
        Fetch::Sequential => {
            let mut stream = connect(addr)?;
            let started = Instant::now();
            for _ in 0..count {
                request(&mut stream, size)?;
            }
            Ok(started.elapsed())
        }
        Fetch::Bundled => {
            let mut stream = connect(addr)?;
            let started = Instant::now();
            request(&mut stream, size * count as usize)?;
            Ok(started.elapsed())
        }
        Fetch::Parallel => {
            let streams = (0..count)
                .map(|_| connect(addr))
                .collect::<io::Result<Vec<_>>>()?;
            let started = Instant::now();
            let workers: Vec<_> = streams
                .into_iter()
                .map(|mut stream| thread::spawn(move || request(&mut stream, size)))
                .collect();
            for worker in workers {
                worker
                    .join()
                    .map_err(|_| io::Error::other("fetch thread panicked"))??;
            }
            Ok(started.elapsed())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_dominate_on_a_slow_round_trip_fast_link() {
        let link = Link::megabits(100, 10.0);
        let sequential = predicted(link, Fetch::Sequential, 20, 10_000);
        let parallel = predicted(link, Fetch::Parallel, 20, 10_000);
        assert_eq!(sequential, Duration::from_millis(2_160));
        assert_eq!(parallel, Duration::from_millis(260));
    }

    #[test]
    fn bandwidth_dominates_on_a_fast_round_trip_slow_link() {
        let link = Link::megabits(1, 1.0);
        let sequential = predicted(link, Fetch::Sequential, 20, 25_000);
        let bundled = predicted(link, Fetch::Bundled, 20, 25_000);
        assert_eq!(sequential, Duration::from_millis(4_020));
        assert_eq!(bundled, Duration::from_millis(4_001));
    }

    #[test]
    fn emulated_link_follows_the_model() {
        let link = Link::megabits(20, 100.0);
        let addr = spawn_server(link).expect("server starts");
        for fetch_mode in Fetch::ALL {
            let measured = fetch(addr, fetch_mode, 5, 10_000).expect("fetch succeeds");
            let expected = predicted(link, fetch_mode, 5, 10_000);
            let error = measured.as_secs_f64() - expected.as_secs_f64();
            assert!(
                (-0.001..0.015).contains(&error),
                "{fetch_mode:?}: measured {measured:?}, expected {expected:?}"
            );
        }
    }
}
