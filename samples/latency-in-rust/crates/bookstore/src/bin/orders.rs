//! The orders service: carts and orders.
//!
//! ```sh
//! orders --port 8080 --db "host=orders-db-link port=5432 user=bookstore dbname=orders" --pool 16
//! ```
//!
//! The password is read from `PGPASSWORD`. Tables are created and filled on
//! first start; with `--replica true` the service waits for them to be
//! replicated instead. `BOOKSTORE_STEP` selects the improvements.

use std::error::Error;

use bookstore::features::Features;
use bookstore::{orders, pg};
use latency_measure::flag;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let telemetry = bookstore::telemetry::Telemetry::start("orders").await?;
    let port: u16 = flag("port", 8080)?;
    let db: String = flag(
        "db",
        String::from("host=orders-db-link port=5432 user=bookstore dbname=orders"),
    )?;
    let features = Features::from_env()?;
    println!("{features}");
    let pool = pg::pool(&db, flag("pool", 16)?)?;
    pg::wait_ready(&pool).await?;
    let role = pg::Role::from_flag(flag("replica", false)?);
    orders::ensure_schema(&pool, role).await?;
    if role == pg::Role::Primary {
        orders::ensure_indexes(&pool, features).await?;
    }
    bookstore::serve(orders::router(pool, features), port).await?;
    telemetry.stop().await;
    Ok(())
}
