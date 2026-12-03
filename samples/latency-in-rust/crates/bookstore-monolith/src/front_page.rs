//! `GET /`: the front page with this month's best sellers.
//!
//! Latency 5.2.2 gives the bookstore's analytical workload as "a batch process
//! to analyze all the recent book orders to determine which products are
//! selling the best". The baseline runs that analysis on every front page
//! view, against the same `orders` table that checkout writes to.

use std::sync::Arc;

use axum::Json;
use axum::extract::State;
use serde::Serialize;
use serde_json::Value;

use crate::api::{ApiError, AppState, Queries, first_row, id, int, text};
use crate::catalog::DAY_MS;

/// Days of orders that count toward the best-seller list.
pub const WINDOW_DAYS: i64 = 30;

#[derive(Debug, Serialize)]
pub struct BestSeller {
    pub id: u64,
    pub title: String,
    pub sold: i64,
}

#[derive(Debug, Serialize)]
pub struct FrontPage {
    pub best_sellers: Vec<BestSeller>,
}

pub async fn front_page(State(state): State<Arc<AppState>>) -> Result<Json<FrontPage>, ApiError> {
    let since = Value::from(state.clock.now_ms() - WINDOW_DAYS * DAY_MS);
    let best_sellers = match state.config.queries {
        Queries::Naive => {
            let sql = "SELECT book_id, sum(quantity) AS sold FROM orders WHERE created_ms > ?1 \
                       GROUP BY book_id ORDER BY sold DESC, book_id LIMIT 10";
            let top = state.db.query(sql, vec![since]).await?;
            let mut out = Vec::with_capacity(top.len());
            for row in top {
                let book = id(&row[0]);
                let title = first_row(
                    state
                        .db
                        .query(
                            "SELECT title FROM books WHERE id = ?1",
                            vec![Value::from(book)],
                        )
                        .await?,
                    "book",
                )?;
                out.push(BestSeller {
                    id: book,
                    title: text(&title[0]),
                    sold: int(&row[1]),
                });
            }
            out
        }
        Queries::Batched => {
            let sql = "SELECT o.book_id, b.title, o.sold FROM \
                       (SELECT book_id, sum(quantity) AS sold FROM orders WHERE created_ms > ?1 \
                        GROUP BY book_id ORDER BY sold DESC, book_id LIMIT 10) o \
                       JOIN books b ON b.id = o.book_id ORDER BY o.sold DESC, o.book_id";
            state
                .db
                .query(sql, vec![since])
                .await?
                .iter()
                .map(|row| BestSeller {
                    id: id(&row[0]),
                    title: text(&row[1]),
                    sold: int(&row[2]),
                })
                .collect()
        }
    };
    Ok(Json(FrontPage { best_sellers }))
}
