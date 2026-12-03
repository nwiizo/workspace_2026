//! `GET /`: the front page with this month's best sellers.
//!
//! The orders service aggregates the last 30 days of orders on every view
//! (the bookstore's analytical workload of Latency 5.2.2, run against the
//! table checkout writes to), and the storefront then asks the catalog for
//! each title, one call per book. Step 2 asks for every title in one call;
//! step 5 keeps the list for 10 s and the titles for 60 s.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use serde::{Deserialize, Serialize};

use super::Storefront;
use crate::error::ApiError;
use crate::features::Feature;
use crate::model::BestSeller;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ListedBook {
    pub id: i64,
    pub title: String,
    pub price_cents: i64,
    pub sold: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrontPage {
    pub best_sellers: Vec<ListedBook>,
}

pub async fn front_page(State(store): State<Arc<Storefront>>) -> Result<Json<FrontPage>, ApiError> {
    let store = store.as_ref();
    let fetch = async {
        Ok(store
            .up
            .orders
            .get::<Vec<BestSeller>>("/best-sellers")
            .await?)
    };
    let top = if store.features.has(Feature::Cache) {
        store.cache.best_sellers(fetch).await?
    } else {
        Arc::new(fetch.await?)
    };
    let ids: Vec<i64> = top.iter().map(|seller| seller.book_id).collect();
    let books = super::summaries(store, &ids).await?;
    let best_sellers = top
        .iter()
        .zip(books)
        .map(|(seller, book)| ListedBook {
            id: book.id,
            title: book.title,
            price_cents: book.price_cents,
            sold: seller.sold,
        })
        .collect();
    Ok(Json(FrontPage { best_sellers }))
}
