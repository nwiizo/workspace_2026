//! `GET /books/{id}`: the product information page.
//!
//! Latency 9.3.2 lists what a product details page needs: product
//! specifications, inventory status, pricing information, and user reviews.
//! The page adds five recommendations and the book's rank among page views.
//!
//! The baseline makes ten calls one after another: specifications, price,
//! all reviews, stock, the recommendation engine, and one summary per
//! recommended book. The steps change how each part is fetched:
//!
//! | Step | Change |
//! | --- | --- |
//! | 2 | the book in one catalog call, the five summaries in another |
//! | 5 | the book and the summaries from the storefront's cache |
//! | 6 | the review summary instead of every review |
//! | 8 | the book, the stock, and the recommendations at the same time |
//! | 9 | a hedged request to the recommendation engine, and a deadline |

use std::cmp::Reverse;
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::extract::{Path, State};
use serde::{Deserialize, Serialize};

use super::{Storefront, Upstreams};
use crate::error::ApiError;
use crate::features::{Feature, Features};
use crate::model::{BookSummary, CatalogPage, Price, Review, Reviews, Specs, Stock};

/// Step 9: ask the recommendation engine again after this long.
pub const HEDGE_AFTER: Duration = Duration::from_millis(10);
/// Step 9: serve the page without recommendations after this long.
pub const RECOMMENDATION_DEADLINE: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BookPage {
    pub id: i64,
    pub title: String,
    pub author: String,
    pub pages: i32,
    pub published: String,
    pub list_price_cents: i64,
    pub sale_price_cents: Option<i64>,
    pub stock: i64,
    pub review_count: usize,
    pub average_rating: f64,
    pub top_reviews: Vec<Review>,
    pub recommendations: Vec<BookSummary>,
    /// True when recommendations were skipped because the engine was too slow.
    pub recommendations_degraded: bool,
    pub view_rank: usize,
}

pub async fn book_page(
    State(store): State<Arc<Storefront>>,
    Path(id): Path<i64>,
) -> Result<Json<BookPage>, ApiError> {
    let store = store.as_ref();
    let (catalog, stock, recommended) = if store.features.has(Feature::Parallel) {
        tokio::try_join!(
            catalog_page(store, id),
            stock(store, id),
            recommendations(store, id)
        )?
    } else {
        let catalog = catalog_page(store, id).await?;
        let stock = stock(store, id).await?;
        (catalog, stock, recommendations(store, id).await?)
    };
    let (review_count, average_rating, top_reviews) = match &catalog.reviews {
        Reviews::All(reviews) => summarize(reviews.clone()),
        Reviews::Summary {
            count,
            average,
            top,
        } => (usize::try_from(*count).unwrap_or(0), *average, top.clone()),
    };
    let specs = &catalog.specs;
    Ok(Json(BookPage {
        id,
        title: specs.title.clone(),
        author: specs.author.clone(),
        pages: specs.pages,
        published: specs.published.clone(),
        list_price_cents: catalog.price.list_cents,
        sale_price_cents: catalog.price.sale_cents,
        stock: stock.stock,
        review_count,
        average_rating,
        top_reviews,
        recommendations: recommended.books,
        recommendations_degraded: recommended.degraded,
        view_rank: store.views.count(id),
    }))
}

/// Specifications, price, and reviews: from the cache from step 5.
async fn catalog_page(store: &Storefront, id: i64) -> Result<Arc<CatalogPage>, ApiError> {
    let fetch = fetch_catalog_page(&store.up, store.features, id);
    if store.features.has(Feature::Cache) {
        store.cache.page(id, fetch).await
    } else {
        fetch.await.map(Arc::new)
    }
}

async fn fetch_catalog_page(
    up: &Upstreams,
    features: Features,
    id: i64,
) -> Result<CatalogPage, ApiError> {
    if features.has(Feature::Batch) {
        let query = if features.has(Feature::ReviewSummary) {
            "?reviews=summary"
        } else {
            ""
        };
        return Ok(up.catalog.get(&format!("/books/{id}/page{query}")).await?);
    }
    let specs: Specs = up.catalog.get(&format!("/books/{id}")).await?;
    let price: Price = up.catalog.get(&format!("/books/{id}/price")).await?;
    let reviews: Vec<Review> = up.catalog.get(&format!("/books/{id}/reviews")).await?;
    Ok(CatalogPage {
        specs,
        price,
        reviews: Reviews::All(reviews),
    })
}

async fn stock(store: &Storefront, id: i64) -> Result<Stock, ApiError> {
    Ok(store.up.inventory.get(&format!("/stock/{id}")).await?)
}

struct Recommended {
    books: Vec<BookSummary>,
    degraded: bool,
}

async fn recommendations(store: &Storefront, id: i64) -> Result<Recommended, ApiError> {
    let path = format!("/recommendations/{id}");
    let related: Vec<i64> = if store.features.has(Feature::HedgeRecommendations) {
        match hedged(&store.up, &path).await {
            Some(related) => related,
            None => {
                return Ok(Recommended {
                    books: Vec::new(),
                    degraded: true,
                });
            }
        }
    } else {
        store.up.externals.get(&path).await?
    };
    Ok(Recommended {
        books: super::summaries(store, &related).await?,
        degraded: false,
    })
}

/// Step 9 (request hedging, Latency 10.2.3): sends a second request when the first has not
/// answered within [`HEDGE_AFTER`], takes whichever answers first, and gives
/// up at [`RECOMMENDATION_DEADLINE`]. A failed request also gives up, since
/// the page is complete without recommendations.
async fn hedged(up: &Upstreams, path: &str) -> Option<Vec<i64>> {
    let deadline = tokio::time::sleep(RECOMMENDATION_DEADLINE);
    let first = up.externals.get::<Vec<i64>>(path);
    tokio::pin!(deadline, first);
    tokio::select! {
        answer = &mut first => return answer.ok(),
        () = tokio::time::sleep(HEDGE_AFTER) => {}
    }
    let second = up.externals.get::<Vec<i64>>(path);
    tokio::pin!(second);
    tokio::select! {
        answer = &mut first => answer.ok(),
        answer = &mut second => answer.ok(),
        () = &mut deadline => None,
    }
}

/// Count, mean rating, and the three highest-rated reviews.
pub fn summarize(mut reviews: Vec<Review>) -> (usize, f64, Vec<Review>) {
    let count = reviews.len();
    let mean = if count == 0 {
        0.0
    } else {
        reviews.iter().map(|r| f64::from(r.rating)).sum::<f64>() / count as f64
    };
    reviews.sort_by_key(|review| Reverse(review.rating));
    reviews.truncate(3);
    (count, mean, reviews)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_keeps_the_three_best_reviews() {
        let reviews = [2, 5, 3, 5, 1]
            .iter()
            .map(|&rating| Review {
                rating,
                body: format!("r{rating}"),
            })
            .collect();
        let (count, mean, top) = summarize(reviews);
        assert_eq!(count, 5);
        assert!((mean - 3.2).abs() < 1e-9);
        assert_eq!(
            top.iter().map(|r| r.rating).collect::<Vec<_>>(),
            vec![5, 5, 3]
        );
    }
}
