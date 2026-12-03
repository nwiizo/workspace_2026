//! The accounts service: customers, in the orders database. Checkout asks it
//! first, as the authentication step of Latency 10.7.1.

use axum::extract::{Path, State};
use axum::routing::get;
use axum::{Json, Router};
use deadpool_postgres::Pool;

use crate::error::ApiError;
use crate::model::Customer;
use crate::pg::{self, DbError, Role};

pub const SETUP_SQL: &str = "
    CREATE TABLE customers (id bigint PRIMARY KEY, name text NOT NULL, address text NOT NULL);
    INSERT INTO customers
      SELECT g, 'Customer ' || g, (1 + g % 9) || '-' || (1 + g % 30) || ' Chiyoda, Tokyo'
      FROM generate_series(1, 10000) g;
    CREATE TABLE accounts_ready ();";

pub async fn ensure_schema(pool: &Pool, role: Role) -> Result<(), DbError> {
    pg::ensure(pool, role, "accounts_ready", SETUP_SQL).await
}

pub fn router(pool: Pool) -> Router {
    Router::new()
        .route("/customers/{id}", get(customer))
        .with_state(pool)
}

async fn customer(
    State(pool): State<Pool>,
    Path(id): Path<i64>,
) -> Result<Json<Customer>, ApiError> {
    let row = pg::query_opt(
        &pool,
        "SELECT name, address FROM customers WHERE id = $1",
        &[&id],
    )
    .await?
    .ok_or(ApiError::NotFound("customer"))?;
    Ok(Json(Customer {
        id,
        name: row.get(0),
        address: row.get(1),
    }))
}
