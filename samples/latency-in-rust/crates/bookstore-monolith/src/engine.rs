//! The order processing engine of Latency 5.1: it looks for orders whose
//! status is `Pending` and ships them, while customers read and place orders
//! in the same table.
//!
//! The baseline polls on a fixed interval, finds pending orders by scanning
//! `orders` (there is no index on the status), and marks each one `Shipped`
//! with its own statement.

use std::sync::Arc;
use std::time::Duration;

use serde_json::Value;

use crate::api::{AppState, int};
use crate::db::DbError;

/// Polls every `every` until the process exits.
pub fn spawn(state: Arc<AppState>, every: Duration) {
    tokio::spawn(async move {
        let mut ticks = tokio::time::interval(every);
        ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticks.tick().await;
            if let Err(error) = ship_pending(&state).await {
                eprintln!("order processing engine: {error}");
            }
        }
    });
}

/// Marks every pending order shipped and returns how many there were.
pub async fn ship_pending(state: &AppState) -> Result<usize, DbError> {
    let pending = state
        .db
        .query(
            "SELECT order_id FROM orders WHERE status = 'Pending'",
            Vec::new(),
        )
        .await?;
    for row in &pending {
        state
            .db
            .query(
                "UPDATE orders SET status = 'Shipped' WHERE order_id = ?1",
                vec![Value::from(int(&row[0]))],
            )
            .await?;
    }
    Ok(pending.len())
}
