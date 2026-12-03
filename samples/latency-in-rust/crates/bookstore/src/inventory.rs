//! The inventory service: stock per book, in the orders database.
//!
//! The baseline API reads the stock and sets it to a given value. A caller
//! that reads, waits for a payment, and writes back what it read minus the
//! quantity loses any decrement made in between (Latency 9.4.1). Step 8
//! reserves with a conditional decrement instead.

use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use deadpool_postgres::Pool;
use serde::{Deserialize, Serialize};

use crate::error::ApiError;
use crate::model::{SALE_BOOK, SALE_STOCK, Stock, StockLevel};
use crate::pg::{self, DbError, Role};

pub fn setup_sql() -> String {
    format!(
        "CREATE TABLE inventory (book_id bigint PRIMARY KEY, stock bigint NOT NULL,
                                 initial_stock bigint NOT NULL);
         INSERT INTO inventory
           SELECT g, s, s FROM generate_series(1, 20000) g,
           LATERAL (SELECT CASE WHEN g = {SALE_BOOK} THEN {SALE_STOCK} ELSE 500 + (g * 7) % 500 END) AS v(s);
         CREATE TABLE inventory_ready ();"
    )
}

pub async fn ensure_schema(pool: &Pool, role: Role) -> Result<(), DbError> {
    pg::ensure(pool, role, "inventory_ready", &setup_sql()).await
}

/// Reads and absolute writes for the baseline; reservations for step 8.
pub fn router(pool: Pool) -> Router {
    Router::new()
        .route("/stock/{id}", get(stock).put(set_stock))
        .route("/stock/{id}/reserve", post(reserve))
        .route("/stock/{id}/release", post(release))
        .route("/admin/stock/{id}", get(level))
        .route("/admin/reset", post(reset))
        .with_state(pool)
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct Quantity {
    pub quantity: i64,
}

/// Takes `quantity` copies if that many are left, in one statement: the
/// check and the decrement cannot be split by another purchase, so no
/// decrement is lost and the stock never goes below zero.
async fn reserve(
    State(pool): State<Pool>,
    Path(id): Path<i64>,
    Json(Quantity { quantity }): Json<Quantity>,
) -> Result<Json<Stock>, ApiError> {
    let row = pg::query_opt(
        &pool,
        "UPDATE inventory SET stock = stock - $1 WHERE book_id = $2 AND stock >= $1 RETURNING stock",
        &[&quantity, &id],
    )
    .await?
    .ok_or(ApiError::OutOfStock(id))?;
    Ok(Json(Stock {
        book_id: id,
        stock: row.get(0),
    }))
}

/// Gives back a reservation whose purchase did not go through.
async fn release(
    State(pool): State<Pool>,
    Path(id): Path<i64>,
    Json(Quantity { quantity }): Json<Quantity>,
) -> Result<Json<Stock>, ApiError> {
    let row = pg::query_opt(
        &pool,
        "UPDATE inventory SET stock = stock + $1 WHERE book_id = $2 RETURNING stock",
        &[&quantity, &id],
    )
    .await?
    .ok_or(ApiError::NotFound("inventory"))?;
    Ok(Json(Stock {
        book_id: id,
        stock: row.get(0),
    }))
}

async fn stock(State(pool): State<Pool>, Path(id): Path<i64>) -> Result<Json<Stock>, ApiError> {
    let row = pg::query_opt(
        &pool,
        "SELECT stock FROM inventory WHERE book_id = $1",
        &[&id],
    )
    .await?
    .ok_or(ApiError::NotFound("inventory"))?;
    Ok(Json(Stock {
        book_id: id,
        stock: row.get(0),
    }))
}

#[derive(Debug, Serialize, Deserialize)]
pub struct NewStock {
    pub stock: i64,
}

async fn set_stock(
    State(pool): State<Pool>,
    Path(id): Path<i64>,
    Json(new): Json<NewStock>,
) -> Result<Json<Stock>, ApiError> {
    let updated = pg::execute(
        &pool,
        "UPDATE inventory SET stock = $1 WHERE book_id = $2",
        &[&new.stock, &id],
    )
    .await?;
    if updated == 0 {
        return Err(ApiError::NotFound("inventory"));
    }
    Ok(Json(Stock {
        book_id: id,
        stock: new.stock,
    }))
}

async fn level(
    State(pool): State<Pool>,
    Path(id): Path<i64>,
) -> Result<Json<StockLevel>, ApiError> {
    let row = pg::query_opt(
        &pool,
        "SELECT stock, initial_stock FROM inventory WHERE book_id = $1",
        &[&id],
    )
    .await?
    .ok_or(ApiError::NotFound("inventory"))?;
    Ok(Json(StockLevel {
        book_id: id,
        stock: row.get(0),
        initial_stock: row.get(1),
    }))
}

/// Restores every book's initial stock before a measurement.
async fn reset(State(pool): State<Pool>) -> Result<Json<u64>, ApiError> {
    let changed = pg::execute(
        &pool,
        "UPDATE inventory SET stock = initial_stock WHERE stock <> initial_stock",
        &[],
    )
    .await?;
    Ok(Json(changed))
}
