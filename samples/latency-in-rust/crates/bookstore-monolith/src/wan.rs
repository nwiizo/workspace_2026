//! A wide-area link between customers and the store.
//!
//! Latency 3.1 starts from a store deployed in us-east-1 with users on other
//! continents, and 3.2.1 puts most users 100 to 150 ms away. This relay sits
//! in front of the API and holds every chunk for half the round-trip time in
//! each direction. A new connection also pays `setup_rtts` round trips before
//! its first bytes arrive, for the TCP handshake (and TLS, if counted).
//!
//! The relay models delay only: no bandwidth limit, loss, or slow start.

use std::io;
use std::net::SocketAddr;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::Instant;

#[derive(Debug, Clone, Copy)]
pub struct Link {
    pub rtt: Duration,
    pub setup_rtts: u32,
}

/// Listens on `listen` and relays each connection to `upstream` through `link`.
pub async fn spawn(listen: SocketAddr, upstream: SocketAddr, link: Link) -> io::Result<SocketAddr> {
    let listener = TcpListener::bind(listen).await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move {
        loop {
            let Ok((client, _)) = listener.accept().await else {
                continue;
            };
            tokio::spawn(async move {
                if let Err(error) = relay(client, upstream, link).await {
                    eprintln!("wan link: {error}");
                }
            });
        }
    });
    Ok(addr)
}

async fn relay(client: TcpStream, upstream: SocketAddr, link: Link) -> io::Result<()> {
    let accepted = Instant::now();
    client.set_nodelay(true)?;
    let server = TcpStream::connect(upstream).await?;
    server.set_nodelay(true)?;
    let (client_read, client_write) = client.into_split();
    let (server_read, server_write) = server.into_split();
    let one_way = link.rtt / 2;
    // The client cannot send its first request before the handshake completes.
    let first_send = accepted + link.rtt * link.setup_rtts;
    let (up, down) = tokio::join!(
        pump(client_read, server_write, one_way, first_send),
        pump(server_read, client_write, one_way, accepted),
    );
    up.and(down)
}

async fn pump(
    mut from: OwnedReadHalf,
    mut to: OwnedWriteHalf,
    one_way: Duration,
    not_before: Instant,
) -> io::Result<()> {
    let (sender, mut receiver) = mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
    let read = async move {
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let n = from.read(&mut buffer).await?;
            if n == 0 {
                return Ok::<_, io::Error>(());
            }
            let arrives = Instant::now().max(not_before) + one_way;
            if sender.send((arrives, buffer[..n].to_vec())).is_err() {
                return Ok(());
            }
        }
    };
    let write = async move {
        while let Some((arrives, bytes)) = receiver.recv().await {
            tokio::time::sleep_until(arrives).await;
            to.write_all(&bytes).await?;
        }
        to.shutdown().await
    };
    let (read, write) = tokio::join!(read, write);
    read.and(write)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn echo_server() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buffer = [0; 64];
                    while let Ok(n) = stream.read(&mut buffer).await {
                        if n == 0 || stream.write_all(&buffer[..n]).await.is_err() {
                            break;
                        }
                    }
                });
            }
        });
        addr
    }

    #[tokio::test]
    async fn new_connections_pay_the_handshake_then_one_rtt_per_exchange() {
        let link = Link {
            rtt: Duration::from_millis(40),
            setup_rtts: 1,
        };
        let any = SocketAddr::from(([127, 0, 0, 1], 0));
        let addr = spawn(any, echo_server().await, link).await.expect("link");
        let mut stream = TcpStream::connect(addr).await.expect("connect");
        let mut reply = [0; 4];
        for (round, minimum) in [(0, 80), (1, 40)] {
            let started = Instant::now();
            stream.write_all(b"ping").await.expect("write");
            stream.read_exact(&mut reply).await.expect("read");
            let elapsed = started.elapsed();
            assert_eq!(&reply, b"ping");
            assert!(
                elapsed >= Duration::from_millis(minimum),
                "round {round}: {elapsed:?}"
            );
            assert!(
                elapsed < Duration::from_millis(minimum + 30),
                "round {round}: {elapsed:?}"
            );
        }
    }
}
