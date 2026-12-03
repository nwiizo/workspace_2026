//! The order processing engine: ships `Pending` orders (Latency 5.1).
//!
//! ```sh
//! order-processor --db "host=orders-db-link port=5432 user=bookstore dbname=orders" --every-ms 200 \
//!   --externals http://externals:8080
//! ```
//!
//! It waits for the orders service to create its tables. `BOOKSTORE_STEP`
//! selects the improvements; from step 9 it asks the warehouse to ship.

use std::error::Error;
use std::time::Duration;

use bookstore::features::Features;
use bookstore::processor::Processor;
use bookstore::upstream::{Upstream, http_client};
use bookstore::{orders, pg};
use latency_measure::flag;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let db: String = flag(
        "db",
        String::from("host=orders-db-link port=5432 user=bookstore dbname=orders"),
    )?;
    let every = Duration::from_millis(flag("every-ms", 200)?);
    let externals: String = flag("externals", String::from("http://externals:8080"))?;
    let features = Features::from_env()?;
    let pool = pg::pool(&db, flag("pool", 2)?)?;
    pg::wait_ready(&pool).await?;
    orders::ensure_schema(&pool, pg::Role::Primary).await?;
    println!("{features}\nshipping pending orders every {every:?}");
    let processor = Processor {
        pool,
        features,
        warehouse: Upstream::new("externals", &externals, http_client()?),
    };
    processor.run(every).await;
    Ok(())
}
