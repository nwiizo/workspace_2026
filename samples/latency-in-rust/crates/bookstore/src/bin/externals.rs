//! Stand-ins for the recommendation engine, payments, warehouse, and logistics.
//!
//! ```sh
//! externals --port 8080 --reco-base-ms 5 --reco-slow-p 0.01 --reco-slow-ms 200 \
//!   --payment-base-ms 20 --payment-slow-p 0.01 --payment-slow-ms 300 \
//!   --warehouse-ms 10 --logistics-ms 15
//! ```

use std::error::Error;
use std::time::Duration;

use bookstore::externals::{self, Profile, Profiles};
use latency_measure::flag;

fn ms(name: &str, default: u64) -> Result<Duration, Box<dyn Error>> {
    Ok(Duration::from_millis(flag(name, default)?))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn Error>> {
    let telemetry = bookstore::telemetry::Telemetry::start("externals").await?;
    let port: u16 = flag("port", 8080)?;
    let profiles = Profiles {
        recommendations: Profile {
            base: ms("reco-base-ms", 5)?,
            slow_probability: flag("reco-slow-p", 0.01)?,
            slow: ms("reco-slow-ms", 200)?,
        },
        payments: Profile {
            base: ms("payment-base-ms", 20)?,
            slow_probability: flag("payment-slow-p", 0.01)?,
            slow: ms("payment-slow-ms", 300)?,
        },
        warehouse: Profile::steady(ms("warehouse-ms", 10)?),
        logistics: Profile::steady(ms("logistics-ms", 15)?),
    };
    println!("{profiles:?}");
    bookstore::serve(externals::router(profiles), port).await?;
    telemetry.stop().await;
    Ok(())
}
