//! A loopback TCP server that pauses periodically, as a stop-the-world garbage
//! collector would, and the two load generators of section 2.5.
//!
//! A request is an 8-byte little-endian sequence number. The server answers
//! requests one at a time, in order, echoing the 8 bytes after a fixed service
//! time. During the last `stall` of every `period` it answers nothing, so
//! requests that arrive meanwhile wait in the socket buffer.

use std::hint::spin_loop;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::thread;
use std::time::{Duration, Instant};

use latency_measure::sleep_until;

/// Pause of length `stall` at the end of every `period`, measured from server start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StallSchedule {
    pub period: Duration,
    pub stall: Duration,
}

impl StallSchedule {
    /// Time a request picked up `elapsed` after server start waits for the current pause to end.
    pub fn remaining_stall(&self, elapsed: Duration) -> Duration {
        let period = self.period.as_nanos();
        if period == 0 {
            return Duration::ZERO;
        }
        let offset = elapsed.as_nanos() % period;
        let stall_start = period - self.stall.as_nanos().min(period);
        if offset < stall_start {
            return Duration::ZERO;
        }
        // The remainder is below one period, which fits in u64 nanoseconds.
        Duration::from_nanos(u64::try_from(period - offset).unwrap_or(u64::MAX))
    }

    /// Share of wall-clock time the server spends paused.
    pub fn paused_fraction(&self) -> f64 {
        self.stall.min(self.period).as_secs_f64() / self.period.as_secs_f64()
    }
}

/// Starts the server on an ephemeral loopback port and returns its address.
///
/// The accept thread runs until the process exits; each connection gets its
/// own thread, and each answers its requests strictly in order.
pub fn spawn(schedule: StallSchedule, service: Duration) -> io::Result<SocketAddr> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let started = Instant::now();
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            thread::spawn(move || serve(stream, schedule, service, started));
        }
    });
    Ok(addr)
}

fn serve(
    mut stream: TcpStream,
    schedule: StallSchedule,
    service: Duration,
    started: Instant,
) -> io::Result<()> {
    stream.set_nodelay(true)?;
    let mut request = [0u8; 8];
    loop {
        match stream.read_exact(&mut request) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            Err(error) => return Err(error),
        }
        let pause = schedule.remaining_stall(started.elapsed());
        if !pause.is_zero() {
            thread::sleep(pause);
        }
        // Spin instead of sleeping: a 200 µs sleep on macOS often lasts much longer.
        let done = Instant::now() + service;
        while Instant::now() < done {
            spin_loop();
        }
        stream.write_all(&request)?;
    }
}

fn connect(addr: SocketAddr) -> io::Result<TcpStream> {
    let stream = TcpStream::connect(addr)?;
    // Without this, Nagle's algorithm can hold small pipelined requests back.
    stream.set_nodelay(true)?;
    Ok(stream)
}

/// Closed loop: send one request, wait for its reply, record, repeat until `duration` passes.
///
/// Latency runs from the actual send to the reply, so a pause delays the next
/// send and only one request observes it.
pub fn closed_loop(addr: SocketAddr, duration: Duration) -> io::Result<Vec<Duration>> {
    let mut stream = connect(addr)?;
    let deadline = Instant::now() + duration;
    let mut latencies = Vec::new();
    let mut reply = [0u8; 8];
    let mut seq: u64 = 0;
    while Instant::now() < deadline {
        let sent = Instant::now();
        stream.write_all(&seq.to_le_bytes())?;
        stream.read_exact(&mut reply)?;
        latencies.push(sent.elapsed());
        seq += 1;
    }
    Ok(latencies)
}

/// Samples from one open-loop run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenLoop {
    /// Reply time minus intended send time, per request.
    pub latencies: Vec<Duration>,
    /// Actual send time minus intended send time, per request. Anything here
    /// is the load generator falling behind, and it is included in `latencies`.
    pub send_lags: Vec<Duration>,
}

/// Open loop: send `count` requests every `interval` without waiting for replies.
///
/// Latency runs from the intended send time, `start + seq × interval`, so a
/// request queued behind a pause is charged for the time it waited.
pub fn open_loop(addr: SocketAddr, interval: Duration, count: u32) -> io::Result<OpenLoop> {
    let stream = connect(addr)?;
    let mut reader = stream.try_clone()?;
    let start = Instant::now() + Duration::from_millis(5);
    let intended = move |seq: u32| start + interval * seq;

    let writer = thread::spawn(move || -> io::Result<Vec<Duration>> {
        let mut stream = stream;
        let mut send_lags = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
        for seq in 0..count {
            sleep_until(intended(seq));
            send_lags.push(Instant::now().saturating_duration_since(intended(seq)));
            stream.write_all(&u64::from(seq).to_le_bytes())?;
        }
        Ok(send_lags)
    });

    let mut latencies = Vec::with_capacity(usize::try_from(count).unwrap_or(0));
    let mut reply = [0u8; 8];
    for _ in 0..count {
        reader.read_exact(&mut reply)?;
        let seq = u32::try_from(u64::from_le_bytes(reply)).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidData, "unexpected sequence number")
        })?;
        latencies.push(Instant::now().saturating_duration_since(intended(seq)));
    }
    let send_lags = writer
        .join()
        .map_err(|_| io::Error::other("open-loop writer thread panicked"))??;
    Ok(OpenLoop {
        latencies,
        send_lags,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const SCHEDULE: StallSchedule = StallSchedule {
        period: Duration::from_millis(100),
        stall: Duration::from_millis(20),
    };

    #[test]
    fn stall_window_is_at_the_end_of_each_period() {
        let ms = Duration::from_millis;
        assert_eq!(SCHEDULE.remaining_stall(ms(50)), Duration::ZERO);
        assert_eq!(SCHEDULE.remaining_stall(ms(80)), ms(20));
        assert_eq!(SCHEDULE.remaining_stall(ms(95)), ms(5));
        assert_eq!(SCHEDULE.remaining_stall(ms(100)), Duration::ZERO);
        assert_eq!(SCHEDULE.remaining_stall(ms(185)), ms(15));
        assert!((SCHEDULE.paused_fraction() - 0.2).abs() < 1e-12);
    }

    #[test]
    fn open_loop_sees_pauses_that_closed_loop_mostly_misses() {
        // Half of every 100 ms is paused. The 10 ms threshold sits above the few
        // milliseconds a macOS load generator can fall behind its schedule, so
        // only waiting behind a pause counts as slow.
        let schedule = StallSchedule {
            period: Duration::from_millis(100),
            stall: Duration::from_millis(50),
        };
        let addr = spawn(schedule, Duration::from_micros(100)).expect("server starts");
        let slow = Duration::from_millis(10);
        let share_slow = |samples: &[Duration]| {
            samples.iter().filter(|&&sample| sample > slow).count() as f64 / samples.len() as f64
        };

        let closed = closed_loop(addr, Duration::from_millis(300)).expect("closed loop runs");
        let open = open_loop(addr, Duration::from_millis(10), 30).expect("open loop runs");

        // About 40% of open-loop requests arrive with more than 10 ms of pause
        // left; a closed-loop client issues only one request per pause.
        assert!(
            share_slow(&closed) < 0.05,
            "closed: {}",
            share_slow(&closed)
        );
        assert!(
            share_slow(&open.latencies) > 0.20,
            "open: {}",
            share_slow(&open.latencies)
        );
        assert_eq!(open.send_lags.len(), open.latencies.len());
    }
}
