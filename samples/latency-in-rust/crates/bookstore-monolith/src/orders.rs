//! The cart, checkout, order history, and the measurement endpoints.
//!
//! Checkout follows the trace of Latency 10.7.1: authentication, inventory
//! check, payment, and fulfillment, each waited for before the next. It writes
//! one `Pending` row per book to `orders` (Latency 5.1). The inventory check
//! reads the stock, the payment runs, and then the stock read earlier minus
//! the quantity is written back. Two purchases of the same book that overlap
//! in that window both succeed and one decrement is lost, the anomaly that
//! serializable transactions rule out (Latency 9.4.1).

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::{ApiError, AppState, first_row, id, int, text};
use crate::catalog::{RESET, SALE_BOOK};

#[derive(Debug, Serialize, Deserialize)]
pub struct CartItem {
    pub book_id: u64,
    pub quantity: u32,
}

/// The cart lives in the database, so adding a book waits for the write.
pub async fn add_to_cart(
    State(state): State<Arc<AppState>>,
    Path(customer): Path<u64>,
    Json(item): Json<CartItem>,
) -> Result<Json<CartItem>, ApiError> {
    state
        .db
        .query(
            "INSERT INTO cart_items (customer_id, book_id, quantity) VALUES (?1, ?2, ?3) \
             ON CONFLICT (customer_id, book_id) DO UPDATE SET quantity = quantity + excluded.quantity",
            vec![
                Value::from(customer),
                Value::from(item.book_id),
                Value::from(item.quantity),
            ],
        )
        .await?;
    Ok(Json(item))
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Confirmation {
    pub order_ids: Vec<i64>,
    pub total_cents: i64,
    pub ship_to: String,
    pub estimated_delivery_days: u32,
}

struct Line {
    book: u64,
    quantity: i64,
    price_cents: i64,
    stock_seen: i64,
}

pub async fn checkout(
    State(state): State<Arc<AppState>>,
    Path(customer): Path<u64>,
) -> Result<Json<Confirmation>, ApiError> {
    let db = &state.db;
    let who = Value::from(customer);

    // Authentication: the customer must exist; the address is where to ship.
    let account = first_row(
        db.query(
            "SELECT name, address FROM customers WHERE id = ?1",
            vec![who.clone()],
        )
        .await?,
        "customer",
    )?;

    let cart = db
        .query(
            "SELECT c.book_id, c.quantity, coalesce(p.sale_cents, p.list_cents) \
             FROM cart_items c JOIN prices p ON p.book_id = c.book_id WHERE c.customer_id = ?1",
            vec![who.clone()],
        )
        .await?;
    if cart.is_empty() {
        return Err(ApiError::EmptyCart);
    }

    // Inventory check: read each book's stock.
    let mut lines = Vec::with_capacity(cart.len());
    for row in cart {
        let book = id(&row[0]);
        let quantity = int(&row[1]);
        let stock = first_row(
            db.query(
                "SELECT stock FROM inventory WHERE book_id = ?1",
                vec![Value::from(book)],
            )
            .await?,
            "inventory",
        )?;
        let stock_seen = int(&stock[0]);
        if stock_seen < quantity {
            return Err(ApiError::OutOfStock(book));
        }
        lines.push(Line {
            book,
            quantity,
            price_cents: int(&row[2]),
            stock_seen,
        });
    }

    let total_cents = lines.iter().map(|l| l.price_cents * l.quantity).sum();
    state
        .services
        .authorize_payment(customer, total_cents)
        .await?;

    // Write back the stock read before the payment, then record the orders.
    let now = Value::from(state.clock.now_ms());
    let mut order_ids = Vec::with_capacity(lines.len());
    for line in &lines {
        db.query(
            "UPDATE inventory SET stock = ?1 WHERE book_id = ?2",
            vec![
                Value::from(line.stock_seen - line.quantity),
                Value::from(line.book),
            ],
        )
        .await?;
        let inserted = db
            .query(
                "INSERT INTO orders (customer_id, book_id, quantity, status, created_ms) \
                 VALUES (?1, ?2, ?3, 'Pending', ?4) RETURNING order_id",
                vec![
                    who.clone(),
                    Value::from(line.book),
                    Value::from(line.quantity),
                    now.clone(),
                ],
            )
            .await?;
        order_ids.push(int(&first_row(inserted, "order")?[0]));
    }
    db.query(
        "DELETE FROM cart_items WHERE customer_id = ?1",
        vec![who.clone()],
    )
    .await?;

    // Fulfillment and the delivery date, both waited for before answering.
    state.services.request_shipment(order_ids.clone()).await?;
    let estimated_delivery_days = state.services.delivery_estimate(customer).await?;
    Ok(Json(Confirmation {
        order_ids,
        total_cents,
        ship_to: format!("{}, {}", text(&account[0]), text(&account[1])),
        estimated_delivery_days,
    }))
}

#[derive(Debug, Serialize, Deserialize)]
pub struct OrderRow {
    pub order_id: i64,
    pub book_id: u64,
    pub quantity: i64,
    pub status: String,
    pub created_ms: i64,
}

/// The customer's latest orders, found by scanning `orders` (no index on the customer).
pub async fn customer_orders(
    State(state): State<Arc<AppState>>,
    Path(customer): Path<u64>,
) -> Result<Json<Vec<OrderRow>>, ApiError> {
    let rows = state
        .db
        .query(
            "SELECT order_id, book_id, quantity, status, created_ms FROM orders \
             WHERE customer_id = ?1 ORDER BY order_id DESC LIMIT 20",
            vec![Value::from(customer)],
        )
        .await?;
    Ok(Json(
        rows.iter()
            .map(|row| OrderRow {
                order_id: int(&row[0]),
                book_id: id(&row[1]),
                quantity: int(&row[2]),
                status: text(&row[3]),
                created_ms: int(&row[4]),
            })
            .collect(),
    ))
}

/// What the measurement checks after a run: whether the sale book was oversold
/// and whether its stock still matches the orders placed.
#[derive(Debug, Serialize, Deserialize)]
pub struct Stats {
    pub sale_book: u64,
    pub initial_stock: i64,
    pub stock: i64,
    /// Copies of the sale book ordered since the last reset.
    pub sold: i64,
    /// Copies sold beyond the initial stock.
    pub oversold: i64,
    /// Stock minus what the orders imply; positive when decrements were lost.
    pub stock_drift: i64,
    pub pending_orders: i64,
}

pub async fn stats(State(state): State<Arc<AppState>>) -> Result<Json<Stats>, ApiError> {
    let book = Value::from(SALE_BOOK);
    let row = first_row(
        state
            .db
            .query(
                "SELECT i.stock, i.initial_stock, \
                 (SELECT coalesce(sum(quantity), 0) FROM orders \
                  WHERE book_id = ?1 AND order_id > (SELECT last_order_id FROM history)), \
                 (SELECT count(*) FROM orders WHERE status = 'Pending') \
                 FROM inventory i WHERE i.book_id = ?1",
                vec![book],
            )
            .await?,
        "inventory",
    )?;
    let (stock, initial_stock, sold) = (int(&row[0]), int(&row[1]), int(&row[2]));
    Ok(Json(Stats {
        sale_book: SALE_BOOK,
        initial_stock,
        stock,
        sold,
        oversold: (sold - initial_stock).max(0),
        stock_drift: stock - (initial_stock - sold),
        pending_orders: int(&row[3]),
    }))
}

/// Returns the store to its generated state before a measurement.
pub async fn reset(State(state): State<Arc<AppState>>) -> Result<Json<Stats>, ApiError> {
    for sql in RESET {
        state.db.query(sql, Vec::new()).await?;
    }
    state
        .views
        .lock()
        .map_err(|_| ApiError::Internal("view counter lock poisoned"))?
        .clear();
    stats(State(state)).await
}
