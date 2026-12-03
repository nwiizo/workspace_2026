//! `GET /books/{id}`: the product information page.
//!
//! Latency 9.3.2 lists what a product details page needs: product
//! specifications, inventory status, pricing information, and user reviews.
//! The page adds five recommendations from the recommendation engine and the
//! book's rank among page views. The baseline fetches these one after another,
//! one statement per lookup.

use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::api::{ApiError, AppState, Queries, first_row, id as as_id, int, text};
use crate::db::Rows;

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct Review {
    pub rating: i64,
    pub body: String,
}

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct Recommendation {
    pub id: u64,
    pub title: String,
    pub price_cents: i64,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct BookPage {
    pub id: u64,
    pub title: String,
    pub author: String,
    pub pages: i64,
    pub published: String,
    pub list_price_cents: i64,
    pub sale_price_cents: Option<i64>,
    pub stock: i64,
    pub review_count: usize,
    pub average_rating: f64,
    pub top_reviews: Vec<Review>,
    pub recommendations: Vec<Recommendation>,
    /// True when recommendations were skipped because the engine was too slow.
    pub recommendations_degraded: bool,
    pub view_rank: usize,
}

/// Specifications, pricing, and stock.
struct Details {
    title: String,
    author: String,
    pages: i64,
    published: String,
    list_cents: i64,
    sale_cents: Option<i64>,
    stock: i64,
}

struct ReviewSummary {
    count: usize,
    average: f64,
    top: Vec<Review>,
}

/// Recommended books, and whether they were skipped for being too slow.
type Recommended = (Vec<Recommendation>, bool);

pub async fn book_page(
    State(state): State<Arc<AppState>>,
    Path(id): Path<u64>,
) -> Result<Json<BookPage>, ApiError> {
    let state = state.as_ref();
    let (details, reviews, (recommendations, degraded)) =
        match (state.config.queries, state.config.parallel) {
            (Queries::Naive, false) => {
                let details = details_one_by_one(state, id).await?;
                let reviews = all_reviews(state, id).await?;
                (details, reviews, recommendations(state, id).await?)
            }
            (Queries::Naive, true) => tokio::try_join!(
                details_in_parallel(state, id),
                all_reviews(state, id),
                recommendations(state, id)
            )?,
            (Queries::Batched, false) => {
                let details = details_joined(state, id).await?;
                let reviews = review_summary(state, id).await?;
                (details, reviews, recommendations(state, id).await?)
            }
            (Queries::Batched, true) => tokio::try_join!(
                details_joined(state, id),
                review_summary(state, id),
                recommendations(state, id)
            )?,
        };
    let view_rank = count_view(state, id)?;
    Ok(Json(BookPage {
        id,
        title: details.title,
        author: details.author,
        pages: details.pages,
        published: details.published,
        list_price_cents: details.list_cents,
        sale_price_cents: details.sale_cents,
        stock: details.stock,
        review_count: reviews.count,
        average_rating: reviews.average,
        top_reviews: reviews.top,
        recommendations,
        recommendations_degraded: degraded,
        view_rank,
    }))
}

/// Counts the view and ranks the book among all viewed books, scanning every
/// entry while holding the one lock.
fn count_view(state: &AppState, id: u64) -> Result<usize, ApiError> {
    let mut views = state
        .views
        .lock()
        .map_err(|_| ApiError::Internal("view counter lock poisoned"))?;
    let count = {
        let entry = views.entry(id).or_insert(0);
        *entry += 1;
        *entry
    };
    Ok(views.values().filter(|&&other| other > count).count() + 1)
}

async fn specs(state: &AppState, id: u64) -> Result<Vec<Value>, ApiError> {
    let sql = "SELECT title, author, pages, published FROM books WHERE id = ?1";
    first_row(state.db.query(sql, vec![Value::from(id)]).await?, "book")
}

async fn pricing(state: &AppState, id: u64) -> Result<Vec<Value>, ApiError> {
    let sql = "SELECT list_cents, sale_cents FROM prices WHERE book_id = ?1";
    first_row(state.db.query(sql, vec![Value::from(id)]).await?, "price")
}

async fn stock(state: &AppState, id: u64) -> Result<Vec<Value>, ApiError> {
    let sql = "SELECT stock FROM inventory WHERE book_id = ?1";
    first_row(
        state.db.query(sql, vec![Value::from(id)]).await?,
        "inventory",
    )
}

fn details_from(specs: &[Value], pricing: &[Value], stock: &[Value]) -> Details {
    Details {
        title: text(&specs[0]),
        author: text(&specs[1]),
        pages: int(&specs[2]),
        published: text(&specs[3]),
        list_cents: int(&pricing[0]),
        sale_cents: pricing[1].as_i64(),
        stock: int(&stock[0]),
    }
}

async fn details_one_by_one(state: &AppState, id: u64) -> Result<Details, ApiError> {
    let specs = specs(state, id).await?;
    let pricing = pricing(state, id).await?;
    let stock = stock(state, id).await?;
    Ok(details_from(&specs, &pricing, &stock))
}

async fn details_in_parallel(state: &AppState, id: u64) -> Result<Details, ApiError> {
    let (specs, pricing, stock) =
        tokio::try_join!(specs(state, id), pricing(state, id), stock(state, id))?;
    Ok(details_from(&specs, &pricing, &stock))
}

async fn details_joined(state: &AppState, id: u64) -> Result<Details, ApiError> {
    let sql = "SELECT b.title, b.author, b.pages, b.published, p.list_cents, p.sale_cents, i.stock \
               FROM books b JOIN prices p ON p.book_id = b.id \
               JOIN inventory i ON i.book_id = b.id WHERE b.id = ?1";
    let row = first_row(state.db.query(sql, vec![Value::from(id)]).await?, "book")?;
    Ok(details_from(&row[0..4], &row[4..6], &row[6..7]))
}

/// Every review row travels to the API, which counts, averages, and sorts them.
async fn all_reviews(state: &AppState, id: u64) -> Result<ReviewSummary, ApiError> {
    let sql = "SELECT rating, body FROM reviews WHERE book_id = ?1";
    Ok(summarize(
        &state.db.query(sql, vec![Value::from(id)]).await?,
    ))
}

/// The database computes the count and mean and returns only the top three.
async fn review_summary(state: &AppState, id: u64) -> Result<ReviewSummary, ApiError> {
    let sql = "SELECT rating, body, count(*) OVER (), avg(rating) OVER () \
               FROM reviews WHERE book_id = ?1 ORDER BY rating DESC LIMIT 3";
    let rows = state.db.query(sql, vec![Value::from(id)]).await?;
    let (count, average) = rows.first().map_or((0, 0.0), |row| {
        (
            usize::try_from(int(&row[2])).unwrap_or_default(),
            row[3].as_f64().unwrap_or_default(),
        )
    });
    let top = rows
        .iter()
        .map(|row| Review {
            rating: int(&row[0]),
            body: text(&row[1]),
        })
        .collect();
    Ok(ReviewSummary {
        count,
        average,
        top,
    })
}

/// Count, mean rating, and the three highest-rated reviews.
fn summarize(rows: &Rows) -> ReviewSummary {
    let mut reviews: Vec<Review> = rows
        .iter()
        .map(|row| Review {
            rating: int(&row[0]),
            body: text(&row[1]),
        })
        .collect();
    let count = reviews.len();
    let average = if count == 0 {
        0.0
    } else {
        reviews.iter().map(|r| r.rating as f64).sum::<f64>() / count as f64
    };
    reviews.sort_by_key(|review| Reverse(review.rating));
    reviews.truncate(3);
    ReviewSummary {
        count,
        average,
        top: reviews,
    }
}

async fn recommendations(state: &AppState, id: u64) -> Result<Recommended, ApiError> {
    let Some(related) = fetch_related(state, id).await? else {
        return Ok((Vec::new(), true));
    };
    let sql_one = "SELECT b.title, p.list_cents FROM books b \
                   JOIN prices p ON p.book_id = b.id WHERE b.id = ?1";
    let mut out = Vec::with_capacity(related.len());
    match state.config.queries {
        Queries::Naive => {
            for other in related {
                let row = first_row(
                    state.db.query(sql_one, vec![Value::from(other)]).await?,
                    "recommended book",
                )?;
                out.push(Recommendation {
                    id: other,
                    title: text(&row[0]),
                    price_cents: int(&row[1]),
                });
            }
        }
        Queries::Batched => {
            let placeholders = (1..=related.len())
                .map(|i| format!("?{i}"))
                .collect::<Vec<_>>()
                .join(", ");
            let sql = format!(
                "SELECT b.id, b.title, p.list_cents FROM books b \
                 JOIN prices p ON p.book_id = b.id WHERE b.id IN ({placeholders})"
            );
            let rows = state
                .db
                .query(&sql, related.iter().map(|&r| Value::from(r)).collect())
                .await?;
            let mut by_id: HashMap<u64, Recommendation> = rows
                .iter()
                .map(|row| {
                    let id = as_id(&row[0]);
                    let rec = Recommendation {
                        id,
                        title: text(&row[1]),
                        price_cents: int(&row[2]),
                    };
                    (id, rec)
                })
                .collect();
            out.extend(related.iter().filter_map(|r| by_id.remove(r)));
        }
    }
    Ok((out, false))
}

/// Calls the recommendation engine with the hedge and timeout of the config.
/// `None` means the timeout expired.
async fn fetch_related(state: &AppState, id: u64) -> Result<Option<Vec<u64>>, ApiError> {
    let services = &state.services;
    let call = async {
        match state.config.reco_hedge_after {
            None => services.recommend(id).await,
            Some(after) => {
                let first = services.recommend(id);
                tokio::pin!(first);
                tokio::select! {
                    result = &mut first => result,
                    () = tokio::time::sleep(after) => {
                        let second = services.recommend(id);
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
        None => Ok(Some(call.await?)),
        Some(limit) => match tokio::time::timeout(limit, call).await {
            Ok(result) => Ok(Some(result?)),
            Err(_) => Ok(None),
        },
    }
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
        let summary = summarize(&rows);
        assert_eq!(summary.count, 5);
        assert!((summary.average - 3.2).abs() < 1e-9);
        assert_eq!(
            summary.top.iter().map(|r| r.rating).collect::<Vec<_>>(),
            vec![5, 5, 3]
        );
    }
}
