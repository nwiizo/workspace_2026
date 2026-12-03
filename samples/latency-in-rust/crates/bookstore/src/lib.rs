//! The online bookstore of Latency (Enberg) as microservices.
//!
//! The services follow the book's own split of the store: a read-heavy
//! product catalog and write-heavy customer orders in separate databases
//! (functional partitioning, Latency 5.3.1), and checkout as a chain of
//! authentication, inventory, payment, and fulfillment (Latency 10.7.1).
//!
//! | Service | Owns | Binary |
//! | --- | --- | --- |
//! | storefront | the customer-facing HTTP API; calls the others | `storefront` |
//! | catalog | books, prices, reviews (catalog database) | `catalog` |
//! | inventory | stock per book (orders database) | `inventory` |
//! | accounts | customers (orders database) | `accounts` |
//! | orders | carts and orders (orders database) | `orders` |
//! | order processor | ships `Pending` orders (Latency 5.1) | `order-processor` |
//! | externals | stand-ins for the recommendation engine, payments, warehouse, logistics | `externals` |
//! | delay link | a TCP relay that adds a round-trip time | `delay-link` |
//!
//! The baseline is deliberately naive, as in the single-process version
//! (`crates/bookstore-monolith`): every lookup is its own call, calls run one
//! after another, checkout writes back the stock it read before the payment,
//! and page views are counted under one global lock.

pub mod accounts;
pub mod catalog;
pub mod error;
pub mod externals;
pub mod features;
pub mod inventory;
pub mod link;
pub mod model;
pub mod orders;
pub mod pg;
pub mod processor;
pub mod storefront;
pub mod telemetry;
pub mod upstream;

use std::net::SocketAddr;

use axum::Router;

/// Serves `app` on all interfaces at `port` until SIGTERM or Ctrl-C, with a
/// server span around each request when tracing is on (step 1).
pub async fn serve(app: Router, port: u16) -> std::io::Result<()> {
    let app = if telemetry::enabled() {
        app.layer(axum::middleware::from_fn(telemetry::trace_request))
    } else {
        app
    };
    let listener = tokio::net::TcpListener::bind(SocketAddr::from(([0, 0, 0, 0], port))).await?;
    println!("listening on {}", listener.local_addr()?);
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
}

/// Resolves when Kubernetes asks the pod to stop (SIGTERM) or on Ctrl-C.
pub async fn shutdown_signal() {
    let ctrl_c = async {
        if tokio::signal::ctrl_c().await.is_err() {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(unix)]
    let terminate = async {
        match tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            Ok(mut stream) => {
                stream.recv().await;
            }
            Err(_) => std::future::pending::<()>().await,
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();
    tokio::select! {
        () = ctrl_c => {}
        () = terminate => {}
    }
}
