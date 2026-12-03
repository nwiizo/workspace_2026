//! The order processing engine of Latency 5.1: it looks for orders whose
//! status is `Pending` and ships them, while customers read and place orders
//! in the same table.
//!
//! The baseline polls on a fixed interval, finds pending orders by scanning
//! `orders` (there is no index on the status until step 6), and marks each
//! one `Shipped` with its own statement; checkout has already asked the
//! warehouse to ship. From step 9 checkout no longer waits for the
//! warehouse: the processor marks every pending order shipped in one
//! statement and asks the warehouse to ship them.

use std::time::Duration;

use deadpool_postgres::Pool;
use reqwest::Method;

use crate::features::{Feature, Features};
use crate::model::Shipment;
use crate::pg::{self, DbError};
use crate::upstream::{Upstream, UpstreamError};

#[derive(Debug, thiserror::Error)]
pub enum ProcessError {
    #[error(transparent)]
    Db(#[from] DbError),
    #[error(transparent)]
    Warehouse(#[from] UpstreamError),
}

pub struct Processor {
    pub pool: Pool,
    pub features: Features,
    /// Where the warehouse is (the externals service).
    pub warehouse: Upstream,
}

impl Processor {
    /// Polls every `every` until the process is asked to stop.
    pub async fn run(&self, every: Duration) {
        let mut ticks = tokio::time::interval(every);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let stop = crate::shutdown_signal();
        tokio::pin!(stop);
        loop {
            tokio::select! {
                () = &mut stop => return,
                _ = ticks.tick() => {
                    if let Err(error) = self.ship_pending().await {
                        eprintln!("order processor: {error}");
                    }
                }
            }
        }
    }

    /// Marks every pending order shipped and returns how many there were.
    pub async fn ship_pending(&self) -> Result<usize, ProcessError> {
        if self.features.has(Feature::DeferShipment) {
            return self.ship_in_one_statement().await;
        }
        let pending = pg::query(
            &self.pool,
            "SELECT order_id FROM orders WHERE status = 'Pending'",
            &[],
        )
        .await?;
        for row in &pending {
            let id: i64 = row.get(0);
            pg::execute(
                &self.pool,
                "UPDATE orders SET status = 'Shipped' WHERE order_id = $1",
                &[&id],
            )
            .await?;
        }
        Ok(pending.len())
    }

    async fn ship_in_one_statement(&self) -> Result<usize, ProcessError> {
        let rows = pg::query(
            &self.pool,
            "UPDATE orders SET status = 'Shipped' WHERE status = 'Pending' RETURNING order_id",
            &[],
        )
        .await?;
        if rows.is_empty() {
            return Ok(0);
        }
        let shipment = Shipment {
            order_ids: rows.iter().map(|row| row.get(0)).collect(),
        };
        let _: bool = self
            .warehouse
            .send(Method::POST, "/shipments", &shipment)
            .await?;
        Ok(rows.len())
    }
}
