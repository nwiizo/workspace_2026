//! The accounts service: customers, asked first at checkout.
//!
//! ```sh
//! accounts --port 8080 --db "host=orders-db-link port=5432 user=bookstore dbname=orders" --pool 16
//! ```
//!
//! The password is read from `PGPASSWORD`. Tables are created and filled on
//! first start.

use std::error::Error;

use bookstore::{accounts, pg};
use latency_measure::flag;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let telemetry = bookstore::telemetry::Telemetry::start("accounts").await?;
    let port: u16 = flag("port", 8080)?;
    let db: String = flag(
        "db",
        String::from("host=orders-db-link port=5432 user=bookstore dbname=orders"),
    )?;
    let pool = pg::pool(&db, flag("pool", 16)?)?;
    pg::wait_ready(&pool).await?;
    let role = pg::Role::from_flag(flag("replica", false)?);
    accounts::ensure_schema(&pool, role).await?;
    bookstore::serve(accounts::router(pool), port).await?;
    telemetry.stop().await;
    Ok(())
}
