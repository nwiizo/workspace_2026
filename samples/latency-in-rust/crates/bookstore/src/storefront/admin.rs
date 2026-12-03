//! Measurement endpoints: reset the store before a run, report whether the
//! sale book was oversold after it, and report what this storefront saw
//! (cache hits, time spent counting page views).

use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::{Method, Uri};
use serde::{Deserialize, Serialize};

use super::{Storefront, ViewTiming};
use crate::error::ApiError;
use crate::model::{SALE_BOOK, Sold, Stats, StockLevel};
use crate::upstream::Relayed;

pub async fn stats(State(store): State<Arc<Storefront>>) -> Result<Json<Stats>, ApiError> {
    let up = &store.up;
    let level: StockLevel = up
        .inventory
        .get(&format!("/admin/stock/{SALE_BOOK}"))
        .await?;
    let sold: Sold = up.orders.get(&format!("/admin/sold/{SALE_BOOK}")).await?;
    Ok(Json(Stats::new(level, sold)))
}

/// Removes orders placed since startup, empties carts, restores stock, and
/// forgets page views and cached entries.
pub async fn reset(State(store): State<Arc<Storefront>>) -> Result<Json<Stats>, ApiError> {
    let up = &store.up;
    let _: u64 = up.orders.send(Method::POST, "/admin/reset", &()).await?;
    let _: u64 = up.inventory.send(Method::POST, "/admin/reset", &()).await?;
    forget(&store);
    stats(State(store)).await
}

/// In a read-only region: resets the primary region and forgets what this
/// storefront has seen.
pub async fn forward_reset(
    State(store): State<Arc<Storefront>>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Result<Relayed, ApiError> {
    let relayed = super::forward(State(Arc::clone(&store)), method, uri, body).await?;
    forget(&store);
    Ok(relayed)
}

fn forget(store: &Storefront) {
    store.views.clear();
    store.forget_customers();
    store.cache.clear();
}

/// What this storefront saw since the last reset.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct LocalStats {
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub view_counting: ViewTiming,
}

pub async fn local(State(store): State<Arc<Storefront>>) -> Json<LocalStats> {
    let (cache_hits, cache_misses) = store.cache.counts();
    Json(LocalStats {
        cache_hits,
        cache_misses,
        view_counting: store.views.timing(),
    })
}
