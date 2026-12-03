//! `GET /products/{id}`: product, stock, review summary, recommendations.
//!
//! The baseline (step 0) is the naive version: every lookup is its own query,
//! the recommendation service is called after the database work, each
//! recommended product is fetched one by one, and the page's popularity rank
//! is computed by scanning a map under one global lock. [`Config`] switches
//! on the improvements of later steps so the same binary measures both.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;
use serde_json::Value;

use crate::db::{Db, Rows};
use crate::reco::RecoClient;

/// How the page's queries are issued.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Queries {
    /// Eight round trips: product, stock, all reviews, and each recommendation.
    Naive,
    /// Three round trips: product joined with stock, review summary with a
    /// window function, and all recommendations with one `IN`.
    Batched,
}

/// Improvements switched on for this run.
#[derive(Debug, Clone, Copy)]
pub struct Config {
    pub queries: Queries,
    /// Call the recommendation service while the database work runs.
    pub parallel_reco: bool,
    /// Give up on recommendations after this long and render the page without them.
    pub reco_timeout: Option<Duration>,
    /// Send a second recommendation request if the first has not answered by then.
    pub reco_hedge_after: Option<Duration>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            queries: Queries::Naive,
            parallel_reco: false,
            reco_timeout: None,
            reco_hedge_after: None,
        }
    }
}

pub struct AppState {
    pub db: Db,
    pub reco: RecoClient,
    pub views: Mutex<HashMap<u64, u64>>,
    pub config: Config,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Review {
    pub rating: i64,
    pub body: String,
}

#[derive(Debug, Serialize, PartialEq)]
pub struct Recommendation {
    pub id: u64,
    pub name: String,
    pub price_cents: i64,
}

#[derive(Debug, Serialize)]
pub struct ProductPage {
    pub id: u64,
    pub name: String,
    pub price_cents: i64,
    pub stock: i64,
    pub review_count: usize,
    pub average_rating: f64,
    pub top_reviews: Vec<Review>,
    pub recommendations: Vec<Recommendation>,
    /// True when recommendations were skipped because the service was too slow.
    pub recommendations_degraded: bool,
    pub view_rank: usize,
}

type ApiError = (StatusCode, String);

fn internal(error: impl std::fmt::Display) -> ApiError {
    (StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
}

pub async fn serve(state: Arc<AppState>, port: u16) -> std::io::Result<SocketAddr> {
    let app = Router::new()
        .route("/products/{id}", get(product_page))
        .with_state(state);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok(addr)
}

fn first_row(rows: Rows, what: &str) -> Result<Vec<Value>, ApiError> {
    rows.into_iter()
        .next()
        .ok_or_else(|| (StatusCode::NOT_FOUND, format!("{what} not found")))
}

fn int(value: &Value) -> i64 {
    value.as_i64().unwrap_or_default()
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

/// Everything the page needs from the database except recommendations.
struct Core {
    name: String,
    price_cents: i64,
    stock: i64,
    review_count: usize,
    average_rating: f64,
    top_reviews: Vec<Review>,
}

async fn product_page(
    State(state): State<Arc<AppState>>,
    Path(id): Path<u64>,
) -> Result<Json<ProductPage>, ApiError> {
    let config = state.config;
    let (core, (recommendations, degraded)) = if config.parallel_reco {
        tokio::try_join!(load_core(&state, id), load_recommendations(&state, id))?
    } else {
        let core = load_core(&state, id).await?;
        (core, load_recommendations(&state, id).await?)
    };

    let view_rank = {
        let mut views = state
            .views
            .lock()
            .map_err(|_| internal("view counter lock poisoned"))?;
        let count = {
            let entry = views.entry(id).or_insert(0);
            *entry += 1;
            *entry
        };
        // Rank = products viewed more often, found by scanning every entry under the lock.
        views.values().filter(|&&other| other > count).count() + 1
    };

    Ok(Json(ProductPage {
        id,
        name: core.name,
        price_cents: core.price_cents,
        stock: core.stock,
        review_count: core.review_count,
        average_rating: core.average_rating,
        top_reviews: core.top_reviews,
        recommendations,
        recommendations_degraded: degraded,
        view_rank,
    }))
}

async fn load_core(state: &AppState, id: u64) -> Result<Core, ApiError> {
    let db = &state.db;
    let key = || vec![Value::from(id)];
    match state.config.queries {
        Queries::Naive => {
            let product = first_row(
                db.query(
                    "SELECT name, price_cents FROM products WHERE id = ?1",
                    key(),
                )
                .await
                .map_err(internal)?,
                "product",
            )?;
            let stock = first_row(
                db.query("SELECT stock FROM inventory WHERE product_id = ?1", key())
                    .await
                    .map_err(internal)?,
                "inventory",
            )?;
            let reviews = db
                .query(
                    "SELECT rating, body FROM reviews WHERE product_id = ?1",
                    key(),
                )
                .await
                .map_err(internal)?;
            let (review_count, average_rating, top_reviews) = summarize(&reviews);
            Ok(Core {
                name: text(&product[0]),
                price_cents: int(&product[1]),
                stock: int(&stock[0]),
                review_count,
                average_rating,
                top_reviews,
            })
        }
        Queries::Batched => {
            let product = first_row(
                db.query(
                    "SELECT p.name, p.price_cents, i.stock FROM products p \
                     JOIN inventory i ON i.product_id = p.id WHERE p.id = ?1",
                    key(),
                )
                .await
                .map_err(internal)?,
                "product",
            )?;
            let top = db
                .query(
                    "SELECT rating, body, count(*) OVER (), avg(rating) OVER () \
                     FROM reviews WHERE product_id = ?1 ORDER BY rating DESC LIMIT 3",
                    key(),
                )
                .await
                .map_err(internal)?;
            let (review_count, average_rating) = top.first().map_or((0, 0.0), |row| {
                (int(&row[2]) as usize, row[3].as_f64().unwrap_or_default())
            });
            Ok(Core {
                name: text(&product[0]),
                price_cents: int(&product[1]),
                stock: int(&product[2]),
                review_count,
                average_rating,
                top_reviews: top
                    .iter()
                    .map(|row| Review {
                        rating: int(&row[0]),
                        body: text(&row[1]),
                    })
                    .collect(),
            })
        }
    }
}

/// Recommended products, and whether they were skipped for being too slow.
async fn load_recommendations(
    state: &AppState,
    id: u64,
) -> Result<(Vec<Recommendation>, bool), ApiError> {
    let related = match fetch_related(state, id).await? {
        Some(related) => related,
        None => return Ok((Vec::new(), true)),
    };
    let db = &state.db;
    let mut out = Vec::with_capacity(related.len());
    match state.config.queries {
        Queries::Naive => {
            for other in related {
                let row = first_row(
                    db.query(
                        "SELECT name, price_cents FROM products WHERE id = ?1",
                        vec![Value::from(other)],
                    )
                    .await
                    .map_err(internal)?,
                    "recommended product",
                )?;
                out.push(Recommendation {
                    id: other,
                    name: text(&row[0]),
                    price_cents: int(&row[1]),
                });
            }
        }
        Queries::Batched => {
            let placeholders = (1..=related.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql =
                format!("SELECT id, name, price_cents FROM products WHERE id IN ({placeholders})");
            let rows = db
                .query(&sql, related.iter().map(|&r| Value::from(r)).collect())
                .await
                .map_err(internal)?;
            let mut by_id: HashMap<u64, Recommendation> = rows
                .iter()
                .map(|row| {
                    let id = int(&row[0]) as u64;
                    (
                        id,
                        Recommendation {
                            id,
                            name: text(&row[1]),
                            price_cents: int(&row[2]),
                        },
                    )
                })
                .collect();
            out.extend(related.iter().filter_map(|r| by_id.remove(r)));
        }
    }
    Ok((out, false))
}

/// Calls the recommendation service, with the hedge and timeout of the config.
/// `None` means the timeout expired.
async fn fetch_related(state: &AppState, id: u64) -> Result<Option<Vec<u64>>, ApiError> {
    let call = async {
        match state.config.reco_hedge_after {
            None => state.reco.recommend(id).await,
            Some(after) => {
                let first = state.reco.recommend(id);
                tokio::pin!(first);
                tokio::select! {
                    result = &mut first => result,
                    () = tokio::time::sleep(after) => {
                        let second = state.reco.recommend(id);
                        tokio::select! {
                            result = &mut first => result,
                            result = second => result,
                        }
                    }
                }
            }
        }
    };
    match state.config.reco_timeout {
        None => call.await.map(Some).map_err(internal),
        Some(limit) => match tokio::time::timeout(limit, call).await {
            Ok(result) => result.map(Some).map_err(internal),
            Err(_) => Ok(None),
        },
    }
}

/// Count, mean rating, and the three highest-rated reviews.
pub fn summarize(rows: &Rows) -> (usize, f64, Vec<Review>) {
    let mut reviews: Vec<Review> = rows
        .iter()
        .map(|row| Review {
            rating: int(&row[0]),
            body: text(&row[1]),
        })
        .collect();
    let count = reviews.len();
    let mean = if count == 0 {
        0.0
    } else {
        reviews.iter().map(|r| r.rating as f64).sum::<f64>() / count as f64
    };
    reviews.sort_by_key(|review| std::cmp::Reverse(review.rating));
    reviews.truncate(3);
    (count, mean, reviews)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn summary_keeps_the_three_best_reviews() {
        let rows: Rows = [2, 5, 3, 5, 1]
            .iter()
            .map(|&r| vec![Value::from(r), Value::from(format!("r{r}"))])
            .collect();
        let (count, mean, top) = summarize(&rows);
        assert_eq!(count, 5);
        assert!((mean - 3.2).abs() < 1e-9);
        assert_eq!(
            top.iter().map(|r| r.rating).collect::<Vec<_>>(),
            vec![5, 5, 3]
        );
    }
}
