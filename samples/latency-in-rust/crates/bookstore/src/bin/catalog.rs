//! The catalog service: books, prices, and reviews.
//!
//! ```sh
//! catalog --port 8080 --db "host=catalog-db-link port=5432 user=bookstore dbname=catalog" --pool 16
//! ```
//!
//! The password is read from `PGPASSWORD`. Tables are created and filled on
//! first start.

use std::error::Error;

use bookstore::{catalog, pg};
use latency_measure::flag;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let telemetry = bookstore::telemetry::Telemetry::start("catalog").await?;
    let port: u16 = flag("port", 8080)?;
    let db: String = flag(
        "db",
        String::from("host=catalog-db-link port=5432 user=bookstore dbname=catalog"),
    )?;
    let pool = pg::pool(&db, flag("pool", 16)?)?;
    pg::wait_ready(&pool).await?;
    let role = pg::Role::from_flag(flag("replica", false)?);
    catalog::ensure_schema(&pool, role).await?;
    bookstore::serve(catalog::router(pool), port).await?;
    telemetry.stop().await;
    Ok(())
}
