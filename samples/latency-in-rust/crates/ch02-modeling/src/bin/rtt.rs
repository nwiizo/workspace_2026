//! Round-trip latency sampled at a fixed interval (section 2.6), reported as
//! percentiles, a histogram, and an eCDF.
//!
//! ICMP echo needs a raw socket or OS-specific datagram support outside the
//! standard library, so this measures the TCP handshake instead: `connect`
//! returns after SYN and SYN-ACK, one network round trip.
//! Without `--target` it measures a loopback listener started in-process.
//!
//! ```sh
//! cargo run --release -p ch02-modeling --bin rtt -- --samples 200 --interval-ms 10
//! cargo run --release -p ch02-modeling --bin rtt -- --target example.com:443 --samples 100 --out rtt.csv
//! cargo run --release -p ch02-modeling --bin rtt -- --input rtt.csv
//! ```

use std::error::Error;
use std::io;
use std::net::{SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use latency_measure::{
    flag, format_duration, read_latency_csv, render_report, sleep_until, write_latency_csv,
};

fn main() -> Result<(), Box<dyn Error>> {
    let input: String = flag("input", String::new())?;
    if !input.is_empty() {
        print!(
            "{}",
            render_report(&read_latency_csv(&PathBuf::from(input))?)
        );
        return Ok(());
    }

    let target: String = flag("target", String::new())?;
    let samples: u32 = flag("samples", 100)?;
    let interval = Duration::from_millis(flag("interval-ms", 1_000)?);
    let timeout = Duration::from_millis(flag("timeout-ms", 1_000)?);
    let output: String = flag("out", String::new())?;

    let addr = if target.is_empty() {
        local_listener()?
    } else {
        // Resolve once so DNS lookups stay out of the measured round trips.
        target
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| format!("{target} did not resolve"))?
    };
    println!(
        "TCP connect to {addr}: {samples} samples every {}, timeout {}",
        format_duration(interval),
        format_duration(timeout)
    );

    let mut latencies = Vec::new();
    let mut timeouts = 0;
    let started = Instant::now();
    for index in 0..samples {
        sleep_until(started + interval * index);
        let sent = Instant::now();
        match TcpStream::connect_timeout(&addr, timeout) {
            Ok(stream) => {
                latencies.push(sent.elapsed());
                drop(stream);
            }
            Err(error) if error.kind() == io::ErrorKind::TimedOut => timeouts += 1,
            Err(error) => return Err(format!("connect to {addr} failed: {error}").into()),
        }
    }

    print!("{}", render_report(&latencies));
    if timeouts > 0 {
        println!(
            "\n{timeouts} of {samples} attempts timed out after {} and are not in the distribution above",
            format_duration(timeout)
        );
    }
    if !output.is_empty() {
        write_latency_csv(&PathBuf::from(&output), &latencies)?;
        println!("wrote {output}");
    }
    Ok(())
}

/// Accepts and immediately closes connections on an ephemeral loopback port.
fn local_listener() -> io::Result<SocketAddr> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    thread::spawn(move || {
        for stream in listener.incoming() {
            drop(stream);
        }
    });
    Ok(addr)
}
