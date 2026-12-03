//! The storefront: the customer-facing API, calling the other services.
//!
//! ```sh
//! storefront --port 8080 --catalog http://catalog:8080 --inventory http://inventory:8080 \
//!   --accounts http://accounts:8080 --orders http://orders:8080 --externals http://externals:8080
//! ```
//!
//! `--writes http://pacific-link:8080` makes it the storefront of a read-only
//! region: carts, checkouts, and the measurement endpoints go to that
//! storefront instead. `BOOKSTORE_STEP` selects the improvements.

use std::error::Error;
use std::sync::Arc;

use bookstore::features::Features;
use bookstore::storefront::{self, Storefront, Upstreams};
use bookstore::upstream::{Upstream, http_client};
use latency_measure::flag;

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let telemetry = bookstore::telemetry::Telemetry::start("storefront").await?;
    let port: u16 = flag("port", 8080)?;
    let features = Features::from_env()?;
    let http = http_client()?;
    let upstream = |name: &'static str| -> Result<Upstream, Box<dyn Error>> {
        let base: String = flag(name, format!("http://{name}:8080"))?;
        Ok(Upstream::new(name, &base, http.clone()))
    };
    let up = Upstreams {
        catalog: upstream("catalog")?,
        inventory: upstream("inventory")?,
        accounts: upstream("accounts")?,
        orders: upstream("orders")?,
        externals: upstream("externals")?,
    };
    let writes: String = flag("writes", String::new())?;
    let writes = (!writes.is_empty()).then(|| Upstream::new("writes", &writes, http.clone()));
    println!("{features}\n{up:?}\nwrites: {writes:?}");
    let store = Arc::new(Storefront::new(up, features, writes));
    store.start();
    bookstore::serve(storefront::router(store), port).await?;
    telemetry.stop().await;
    Ok(())
}
