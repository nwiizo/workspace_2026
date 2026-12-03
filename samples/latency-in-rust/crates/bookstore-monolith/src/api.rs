//! The store's HTTP API, its shared state, and the switches for each step.
//!
//! The baseline is the naive store: every lookup is its own statement, the
//! product page fetches its parts one after another, checkout waits for every
//! downstream system, and page views are counted under one global lock.
//! [`Config`] turns on the improvements of later steps so the same binary
//! measures both sides of each change.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde_json::Value;

use crate::catalog::StoreClock;
use crate::db::{Db, DbError, Rows};
use crate::services::{ServiceError, Services};
use crate::{book_page, front_page, orders};

/// How pages issue their statements.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Queries {
    /// One statement per lookup, including one per recommended or best-selling book.
    Naive,
    /// Joins, a window function for the review summary, and `IN` lists.
    Batched,
}

/// Improvements switched on for this run.
#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub queries: Queries,
    /// Fetch the product page's parts at the same time (Latency 9.3.2).
    pub parallel: bool,
    /// Give up on recommendations after this long and render the page without them.
    pub reco_timeout: Option<Duration>,
    /// Send a second recommendation request if the first has not answered by then.
    pub reco_hedge_after: Option<Duration>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            queries: Queries::Naive,
            parallel: false,
            reco_timeout: None,
            reco_hedge_after: None,
        }
    }
}

pub struct AppState {
    pub db: Db,
    pub services: Services,
    /// Page views per book, behind one lock (the shared counter of Latency 8.1).
    pub views: Mutex<HashMap<u64, u64>>,
    pub clock: StoreClock,
    pub config: Config,
}

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("{0} not found")]
    NotFound(&'static str),
    #[error("book {0} is out of stock")]
    OutOfStock(u64),
    #[error("the cart is empty")]
    EmptyCart,
    #[error(transparent)]
    Db(#[from] DbError),
    #[error(transparent)]
    Service(#[from] ServiceError),
    #[error("{0}")]
    Internal(&'static str),
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = match self {
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::OutOfStock(_) | Self::EmptyCart => StatusCode::CONFLICT,
            Self::Db(_) | Self::Service(_) | Self::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
        };
        (status, self.to_string()).into_response()
    }
}

pub fn router(state: Arc<AppState>) -> Router {
    Router::new()
        .route("/", get(front_page::front_page))
        .route("/books/{id}", get(book_page::book_page))
        .route("/cart/{customer}/items", post(orders::add_to_cart))
        .route("/checkout/{customer}", post(orders::checkout))
        .route("/customers/{customer}/orders", get(orders::customer_orders))
        .route("/admin/stats", get(orders::stats))
        .route("/admin/reset", post(orders::reset))
        .with_state(state)
}

/// Serves the API on `addr` and returns the bound address.
pub async fn serve(state: Arc<AppState>, addr: SocketAddr) -> std::io::Result<SocketAddr> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    tokio::spawn(async move { axum::serve(listener, router(state)).await });
    Ok(bound)
}

pub(crate) fn first_row(rows: Rows, what: &'static str) -> Result<Vec<Value>, ApiError> {
    rows.into_iter().next().ok_or(ApiError::NotFound(what))
}

pub(crate) fn int(value: &Value) -> i64 {
    value.as_i64().unwrap_or_default()
}

pub(crate) fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

/// A positive SQLite integer as an id; generated ids always fit.
pub(crate) fn id(value: &Value) -> u64 {
    u64::try_from(int(value)).unwrap_or_default()
}
