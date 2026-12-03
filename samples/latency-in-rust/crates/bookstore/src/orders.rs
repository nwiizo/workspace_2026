//! The orders service: carts and orders, in the orders database.
//!
//! The `orders` table has the columns of Latency 5.1 (order id, customer id,
//! product id, status). Customers read their orders, checkout inserts
//! `Pending` rows, the order processor ships them, and the front page's
//! best-seller query aggregates the same table (the bookstore's analytical
//! workload of 5.2.2). There is no index besides the primary key, so finding
//! a customer's orders, the pending ones, or this month's scans the table.

use std::time::Duration;

use axum::extract::{Path, Query, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use deadpool_postgres::Pool;
use serde::Deserialize;

use crate::error::ApiError;
use crate::features::{Feature, Features};
use crate::model::{BestSeller, CartItem, NewOrder, OrderRow, Placed, Sold};
use crate::pg::{self, DbError, Role};

/// Days of orders that count toward the best-seller list.
pub const WINDOW_DAYS: i32 = 30;

/// Carts, and 100,000 shipped orders spread over the last 90 days, skewed
/// toward low book ids like a best-seller list. `setseed` makes the history
/// the same on every fresh database.
pub const SETUP_SQL: &str = "
    CREATE TABLE cart_items (customer_id bigint NOT NULL, book_id bigint NOT NULL,
                             quantity bigint NOT NULL, PRIMARY KEY (customer_id, book_id));
    CREATE TABLE orders (order_id bigserial PRIMARY KEY, customer_id bigint NOT NULL,
                         book_id bigint NOT NULL, quantity bigint NOT NULL,
                         status text NOT NULL, created_at timestamptz NOT NULL);
    SELECT setseed(0.42);
    INSERT INTO orders (customer_id, book_id, quantity, status, created_at)
      SELECT 1 + floor(random() * 10000)::bigint,
             least(20000, 1 + floor(20000 * power(random(), 3))::bigint),
             1 + floor(random() * 2)::bigint,
             'Shipped',
             now() - random() * interval '90 days'
      FROM generate_series(1, 100000);
    CREATE TABLE history AS SELECT max(order_id) AS last_order_id FROM orders;
    ANALYZE;
    CREATE TABLE orders_ready ();";

pub async fn ensure_schema(pool: &Pool, role: Role) -> Result<(), DbError> {
    pg::ensure(pool, role, "orders_ready", SETUP_SQL).await
}

/// Step 6: an index for each customer's orders, newest first, and a partial
/// index on the pending orders the processor looks for. Created on the
/// primary; replicas receive them by replication.
pub async fn ensure_indexes(pool: &Pool, features: Features) -> Result<(), DbError> {
    if !features.has(Feature::Indexes) {
        return Ok(());
    }
    let client = pool.get().await?;
    client
        .batch_execute(
            "CREATE INDEX IF NOT EXISTS orders_by_customer ON orders (customer_id, order_id DESC);
             CREATE INDEX IF NOT EXISTS orders_pending ON orders (order_id) WHERE status = 'Pending';
             ANALYZE orders;",
        )
        .await?;
    Ok(())
}

#[derive(Clone)]
struct Orders {
    pool: Pool,
    features: Features,
}

pub fn router(pool: Pool, features: Features) -> Router {
    Router::new()
        .route("/carts/{customer}", get(cart))
        .route("/carts/{customer}/items", post(add_to_cart))
        .route("/orders", post(place))
        .route("/customers/{customer}/orders", get(customer_orders))
        .route("/best-sellers", get(best_sellers))
        .route("/admin/sold/{book}", get(sold))
        .route("/admin/reset", post(reset))
        .with_state(Orders { pool, features })
}

async fn add_to_cart(
    State(Orders { pool, .. }): State<Orders>,
    Path(customer): Path<i64>,
    Json(item): Json<CartItem>,
) -> Result<Json<CartItem>, ApiError> {
    pg::execute(
        &pool,
        "INSERT INTO cart_items (customer_id, book_id, quantity) VALUES ($1, $2, $3) \
         ON CONFLICT (customer_id, book_id) DO UPDATE SET quantity = cart_items.quantity + excluded.quantity",
        &[&customer, &item.book_id, &item.quantity],
    )
    .await?;
    Ok(Json(item))
}

async fn cart(
    State(Orders { pool, .. }): State<Orders>,
    Path(customer): Path<i64>,
) -> Result<Json<Vec<CartItem>>, ApiError> {
    let rows = pg::query(
        &pool,
        "SELECT book_id, quantity FROM cart_items WHERE customer_id = $1 ORDER BY book_id",
        &[&customer],
    )
    .await?;
    Ok(Json(
        rows.iter()
            .map(|row| CartItem {
                book_id: row.get(0),
                quantity: row.get(1),
            })
            .collect(),
    ))
}

/// Inserts one `Pending` row per line and empties the cart.
async fn place(
    State(Orders { pool, features }): State<Orders>,
    Json(order): Json<NewOrder>,
) -> Result<Json<Placed>, ApiError> {
    let Json(mut placed) = if features.has(Feature::Batch) {
        place_in_one_statement(&pool, &order).await?
    } else {
        place_line_by_line(&pool, &order).await?
    };
    if features.has(Feature::ReadYourWrites) {
        // Read after the commit: the log has been flushed at least this far.
        let row = pg::query_one(&pool, "SELECT pg_current_wal_lsn()::text", &[]).await?;
        placed.lsn = Some(row.get(0));
    }
    Ok(Json(placed))
}

/// Waits until this database shows everything committed up to `lsn`: at
/// once on a primary, after replaying that far on a replica. Gives up after
/// two seconds and answers with what it has.
async fn wait_for_replay(pool: &Pool, lsn: &str) -> Result<(), ApiError> {
    for _ in 0..2_000 {
        let caught_up: bool = pg::query_one(
            pool,
            "SELECT coalesce(pg_last_wal_replay_lsn() >= $1::text::pg_lsn, true)",
            &[&lsn],
        )
        .await?
        .get(0);
        if caught_up {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    eprintln!("replica did not reach {lsn} within 2 s");
    Ok(())
}

#[derive(Debug, Deserialize)]
struct HistoryQuery {
    /// Step 3: a commit position the answer must include.
    after_lsn: Option<String>,
}

/// The baseline: each row its own statement, then the cart, a round trip each.
async fn place_line_by_line(pool: &Pool, order: &NewOrder) -> Result<Json<Placed>, ApiError> {
    let mut order_ids = Vec::with_capacity(order.lines.len());
    for line in &order.lines {
        let row = pg::query_opt(
            pool,
            "INSERT INTO orders (customer_id, book_id, quantity, status, created_at) \
             VALUES ($1, $2, $3, 'Pending', now()) RETURNING order_id",
            &[&order.customer, &line.book_id, &line.quantity],
        )
        .await?
        .ok_or(ApiError::NotFound("inserted order"))?;
        order_ids.push(row.get(0));
    }
    pg::execute(
        pool,
        "DELETE FROM cart_items WHERE customer_id = $1",
        &[&order.customer],
    )
    .await?;
    Ok(Json(Placed {
        order_ids,
        lsn: None,
    }))
}

/// Step 2: every row and the emptied cart in one statement, one round trip.
async fn place_in_one_statement(pool: &Pool, order: &NewOrder) -> Result<Json<Placed>, ApiError> {
    let books: Vec<i64> = order.lines.iter().map(|l| l.book_id).collect();
    let quantities: Vec<i64> = order.lines.iter().map(|l| l.quantity).collect();
    let rows = pg::query(
        pool,
        "WITH placed AS ( \
           INSERT INTO orders (customer_id, book_id, quantity, status, created_at) \
           SELECT $1, line.book_id, line.quantity, 'Pending', now() \
           FROM unnest($2::bigint[], $3::bigint[]) AS line(book_id, quantity) \
           RETURNING order_id), \
         emptied AS (DELETE FROM cart_items WHERE customer_id = $1) \
         SELECT order_id FROM placed ORDER BY order_id",
        &[&order.customer, &books, &quantities],
    )
    .await?;
    Ok(Json(Placed {
        order_ids: rows.iter().map(|row| row.get(0)).collect(),
        lsn: None,
    }))
}

async fn customer_orders(
    State(Orders { pool, .. }): State<Orders>,
    Path(customer): Path<i64>,
    Query(query): Query<HistoryQuery>,
) -> Result<Json<Vec<OrderRow>>, ApiError> {
    if let Some(lsn) = &query.after_lsn {
        wait_for_replay(&pool, lsn).await?;
    }
    let rows = pg::query(
        &pool,
        "SELECT order_id, book_id, quantity, status, \
                (extract(epoch FROM created_at) * 1000)::bigint \
         FROM orders WHERE customer_id = $1 ORDER BY order_id DESC LIMIT 20",
        &[&customer],
    )
    .await?;
    Ok(Json(
        rows.iter()
            .map(|row| OrderRow {
                order_id: row.get(0),
                book_id: row.get(1),
                quantity: row.get(2),
                status: row.get(3),
                created_ms: row.get(4),
            })
            .collect(),
    ))
}

async fn best_sellers(
    State(Orders { pool, .. }): State<Orders>,
) -> Result<Json<Vec<BestSeller>>, ApiError> {
    let rows = pg::query(
        &pool,
        "SELECT book_id, sum(quantity)::bigint AS sold FROM orders \
         WHERE created_at > now() - make_interval(days => $1) \
         GROUP BY book_id ORDER BY sold DESC, book_id LIMIT 10",
        &[&WINDOW_DAYS],
    )
    .await?;
    Ok(Json(
        rows.iter()
            .map(|row| BestSeller {
                book_id: row.get(0),
                sold: row.get(1),
            })
            .collect(),
    ))
}

async fn sold(
    State(Orders { pool, .. }): State<Orders>,
    Path(book): Path<i64>,
) -> Result<Json<Sold>, ApiError> {
    let row = pg::query_opt(
        &pool,
        "SELECT (SELECT coalesce(sum(quantity), 0)::bigint FROM orders \
                 WHERE book_id = $1 AND order_id > (SELECT last_order_id FROM history)), \
                (SELECT count(*) FROM orders WHERE status = 'Pending')",
        &[&book],
    )
    .await?
    .ok_or(ApiError::NotFound("sales"))?;
    Ok(Json(Sold {
        book_id: book,
        sold: row.get(0),
        pending_orders: row.get(1),
    }))
}

/// Removes orders placed since startup and empties every cart.
async fn reset(State(Orders { pool, .. }): State<Orders>) -> Result<Json<u64>, ApiError> {
    let removed = pg::execute(
        &pool,
        "DELETE FROM orders WHERE order_id > (SELECT last_order_id FROM history)",
        &[],
    )
    .await?;
    pg::execute(&pool, "DELETE FROM cart_items", &[]).await?;
    Ok(Json(removed))
}
