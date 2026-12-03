//! The storefront: the customer-facing HTTP API, built from calls to the
//! other services.
//!
//! The baseline makes every call on its own and one after another, so a page
//! costs the sum of its calls (Latency 9.3.2), and counts page views under
//! one global lock (the shared counter of Latency 8.1). [`Features`] switches
//! on the improvements of each step.
//!
//! A storefront given a `writes` upstream serves a read-only region (step 3):
//! it answers pages from nearby read replicas and passes carts, checkouts,
//! and the measurement endpoints on to the primary region's storefront.

mod admin;
mod book_page;
mod cache;
mod checkout;
mod front_page;
mod views;

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::header::CONTENT_TYPE;
use axum::http::{Method, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use tokio::task::JoinHandle;

pub use admin::LocalStats;
pub use book_page::{BookPage, HEDGE_AFTER, RECOMMENDATION_DEADLINE, summarize};
pub use cache::Caches;
pub use checkout::Confirmation;
pub use front_page::{FrontPage, ListedBook};
pub use views::{ViewTiming, Views};

use crate::error::ApiError;
use crate::features::{Feature, Features};
use crate::model::BookSummary;
use crate::upstream::{Relayed, Upstream};

/// The services the storefront calls.
#[derive(Debug, Clone)]
pub struct Upstreams {
    pub catalog: Upstream,
    pub inventory: Upstream,
    pub accounts: Upstream,
    pub orders: Upstream,
    /// Recommendation engine, payments, warehouse, and logistics.
    pub externals: Upstream,
}

pub struct Storefront {
    pub up: Upstreams,
    pub features: Features,
    /// The primary region's storefront, when this one serves a read-only region.
    pub writes: Option<Upstream>,
    pub views: Views,
    pub cache: Caches,
    /// Step 10: cart writes forwarded behind the answer, per customer.
    pending_carts: Mutex<HashMap<i64, Vec<JoinHandle<()>>>>,
    /// Step 3: each customer's last checkout's commit position, in a
    /// read-only region.
    last_writes: Mutex<HashMap<i64, String>>,
}

impl Storefront {
    pub fn new(up: Upstreams, features: Features, writes: Option<Upstream>) -> Self {
        let views = if features.has(Feature::LockFreeViews) {
            Views::lock_free()
        } else {
            Views::locked()
        };
        Self {
            up,
            features,
            writes,
            views,
            cache: Caches::default(),
            pending_carts: Mutex::new(HashMap::new()),
            last_writes: Mutex::new(HashMap::new()),
        }
    }

    /// The commit position the customer's next read must include, if any.
    pub fn last_write(&self, customer: i64) -> Option<String> {
        if !self.features.has(Feature::ReadYourWrites) || self.writes.is_none() {
            return None;
        }
        self.last_writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&customer)
            .cloned()
    }

    fn remember_write(&self, customer: i64, relayed: &Relayed) {
        if !self.features.has(Feature::ReadYourWrites) || !relayed.status.is_success() {
            return;
        }
        let Ok(confirmation) = serde_json::from_slice::<Confirmation>(&relayed.body) else {
            return;
        };
        if let Some(lsn) = confirmation.lsn {
            self.last_writes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .insert(customer, lsn);
        }
    }

    /// Forgets what this storefront remembers about customers, before a measurement.
    pub fn forget_customers(&self) {
        self.last_writes
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear();
    }

    /// Starts the background work the features need: from step 7, refreshing
    /// the ranking of page views every second.
    pub fn start(self: &Arc<Self>) {
        if !self.views.is_lock_free() {
            return;
        }
        let store = Arc::clone(self);
        tokio::spawn(async move {
            let mut ticks = tokio::time::interval(Duration::from_secs(1));
            loop {
                ticks.tick().await;
                store.views.refresh();
            }
        });
    }
}

/// Title and price of each book, in order: from the cache from step 5, in
/// one catalog call from step 2, one call per book before that.
async fn summaries(store: &Storefront, ids: &[i64]) -> Result<Vec<BookSummary>, ApiError> {
    let fetch = |ids: Vec<i64>| fetch_summaries(&store.up, store.features, ids);
    if store.features.has(Feature::Cache) {
        store.cache.summaries(ids, fetch).await
    } else {
        fetch(ids.to_vec()).await
    }
}

async fn fetch_summaries(
    up: &Upstreams,
    features: Features,
    ids: Vec<i64>,
) -> Result<Vec<BookSummary>, ApiError> {
    if features.has(Feature::Batch) {
        let ids: Vec<String> = ids.iter().map(i64::to_string).collect();
        let path = format!("/summaries?ids={}", ids.join(","));
        return Ok(up.catalog.get(&path).await?);
    }
    let mut summaries = Vec::with_capacity(ids.len());
    for id in ids {
        summaries.push(up.catalog.get(&format!("/books/{id}/summary")).await?);
    }
    Ok(summaries)
}

pub fn router(store: Arc<Storefront>) -> Router {
    let reads = Router::new()
        .route("/", get(front_page::front_page))
        .route("/books/{id}", get(book_page::book_page))
        .route(
            "/customers/{customer}/orders",
            get(checkout::customer_orders),
        )
        .route("/admin/local", get(admin::local));
    let writes = if store.writes.is_some() {
        Router::new()
            .route("/cart/{customer}/items", post(forward_cart))
            .route("/checkout/{customer}", post(forward_checkout))
            .route("/admin/stats", get(forward))
            .route("/admin/reset", post(admin::forward_reset))
    } else {
        Router::new()
            .route("/cart/{customer}/items", post(checkout::add_to_cart))
            .route("/checkout/{customer}", post(checkout::checkout))
            .route("/admin/stats", get(admin::stats))
            .route("/admin/reset", post(admin::reset))
    };
    reads.merge(writes).with_state(store)
}

fn path_of(uri: &Uri) -> String {
    uri.path_and_query()
        .map_or(uri.path(), |p| p.as_str())
        .to_owned()
}

fn primary(store: &Storefront) -> Result<Upstream, ApiError> {
    store
        .writes
        .clone()
        .ok_or(ApiError::NotFound("primary region"))
}

/// Passes a request on to the primary region's storefront.
async fn forward(
    State(store): State<Arc<Storefront>>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Result<Relayed, ApiError> {
    Ok(primary(&store)?.relay(method, &path_of(&uri), body).await?)
}

/// Passes an "add to cart" on. From step 10 it answers at once and forwards
/// the write behind the answer (an optimistic update, Latency 11.3).
async fn forward_cart(
    State(store): State<Arc<Storefront>>,
    Path(customer): Path<i64>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Result<Response, ApiError> {
    let writes = primary(&store)?;
    let path = path_of(&uri);
    if !store.features.has(Feature::OptimisticCart) {
        return Ok(writes.relay(method, &path, body).await?.into_response());
    }
    let answer = body.clone();
    let task = tokio::spawn(async move {
        match writes.relay(method, &path, body).await {
            Ok(relayed) if relayed.status.is_success() => {}
            Ok(relayed) => eprintln!("forwarded cart write {path}: {}", relayed.status),
            Err(error) => eprintln!("forwarded cart write {path}: {error}"),
        }
    });
    store
        .pending_carts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .entry(customer)
        .or_default()
        .push(task);
    Ok(([(CONTENT_TYPE, "application/json")], answer).into_response())
}

/// Passes a checkout on, after the customer's forwarded cart writes have
/// arrived (step 10), so the checkout sees the cart the customer was shown.
async fn forward_checkout(
    State(store): State<Arc<Storefront>>,
    Path(customer): Path<i64>,
    method: Method,
    uri: Uri,
    body: Bytes,
) -> Result<Relayed, ApiError> {
    let waiting = store
        .pending_carts
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&customer)
        .unwrap_or_default();
    for task in waiting {
        // A failed write was logged; the checkout then finds what arrived.
        let _ = task.await;
    }
    let relayed = primary(&store)?.relay(method, &path_of(&uri), body).await?;
    store.remember_write(customer, &relayed);
    Ok(relayed)
}
