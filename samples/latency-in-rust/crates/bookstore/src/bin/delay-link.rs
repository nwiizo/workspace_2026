//! A TCP relay that adds a round-trip time in front of a service.
//!
//! ```sh
//! delay-link --port 8080 --upstream storefront:8080 --rtt-ms 150 --setup-rtts 1
//! delay-link --port 5432 --upstream catalog-db:5432 --rtt-us 1000 --setup-rtts 0
//! ```
//!
//! `--rtt-us` overrides `--rtt-ms` when given.

use std::error::Error;
use std::net::SocketAddr;
use std::time::Duration;

use bookstore::link::{self, Link};
use latency_measure::flag;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let port: u16 = flag("port", 8080)?;
    let upstream: String = flag("upstream", String::new())?;
    if upstream.is_empty() {
        return Err("--upstream host:port is required".into());
    }
    let rtt_us: u64 = flag("rtt-us", 0)?;
    let rtt = if rtt_us > 0 {
        Duration::from_micros(rtt_us)
    } else {
        Duration::from_millis(flag("rtt-ms", 150)?)
    };
    let link = Link {
        rtt,
        setup_rtts: flag("setup-rtts", 1)?,
    };
    let addr = link::spawn(
        SocketAddr::from(([0, 0, 0, 0], port)),
        upstream.clone(),
        link,
    )?;
    println!("relaying {addr} -> {upstream} with {link:?}");
    bookstore::shutdown_signal().await;
    Ok(())
}
