//! The catalog service: books, prices, and reviews, in the catalog database.
//!
//! The catalog is the read-heavy side of the functional split in Latency
//! 5.3.1. Each endpoint runs one statement.

use std::collections::HashMap;

use axum::extract::{Path, Query, State};
use axum::routing::get;
use axum::{Json, Router};
use deadpool_postgres::Pool;
use serde::Deserialize;

use crate::error::ApiError;
use crate::model::{BookSummary, CatalogPage, Price, Review, Reviews, SALE_BOOK, Specs};
use crate::pg::{self, DbError, Role};

/// 20,000 books, their prices (the sale book at 30% off), and 5 to 40 reviews
/// per book, about 450,000 in all, generated inside the database.
pub fn setup_sql() -> String {
    format!(
        "CREATE TABLE books (id bigint PRIMARY KEY, title text NOT NULL, author text NOT NULL,
                             pages integer NOT NULL, published date NOT NULL);
         CREATE TABLE prices (book_id bigint PRIMARY KEY, list_cents bigint NOT NULL, sale_cents bigint);
         CREATE TABLE reviews (id bigserial PRIMARY KEY, book_id bigint NOT NULL,
                               rating integer NOT NULL, body text NOT NULL);
         INSERT INTO books
           SELECT g, 'Book ' || g, 'Author ' || (g % 3000), 120 + (g * 17) % 800,
                  make_date(2010 + (g % 16)::int, 1 + (g % 12)::int, 1)
           FROM generate_series(1, 20000) g;
         INSERT INTO prices
           SELECT g, 900 + (g * 37) % 4000,
                  CASE WHEN g = {SALE_BOOK} THEN (900 + (g * 37) % 4000) * 7 / 10 END
           FROM generate_series(1, 20000) g;
         INSERT INTO reviews (book_id, rating, body)
           SELECT b, 1 + (b + n * 3) % 5,
                  'Review ' || n || ' of book ' || b || ': rated ' || (1 + (b + n * 3) % 5)
                  || ' out of 5 after a week of reading.'
           FROM generate_series(1, 20000) b
           CROSS JOIN LATERAL generate_series(0, 4 + (b * 13) % 36) n;
         CREATE INDEX reviews_by_book ON reviews (book_id);
         CREATE TABLE review_summaries AS
           SELECT book_id, count(*) AS review_count, avg(rating)::float8 AS average_rating
           FROM reviews GROUP BY book_id;
         ALTER TABLE review_summaries ADD PRIMARY KEY (book_id);
         ANALYZE;
         CREATE TABLE catalog_ready ();"
    )
}

pub async fn ensure_schema(pool: &Pool, role: Role) -> Result<(), DbError> {
    pg::ensure(pool, role, "catalog_ready", &setup_sql()).await
}

/// The one-statement-per-call endpoints of the baseline, and two that answer
/// in one round trip to the database what the baseline needs several calls
/// for: `/books/{id}/page` and `/summaries?ids=1,2,3` (step 2). With
/// `?reviews=summary` the page carries the review summary kept in
/// `review_summaries` instead of every review (step 6).
pub fn router(pool: Pool) -> Router {
    Router::new()
        .route("/books/{id}", get(specs))
        .route("/books/{id}/price", get(price))
        .route("/books/{id}/summary", get(summary))
        .route("/books/{id}/reviews", get(reviews))
        .route("/books/{id}/page", get(page))
        .route("/summaries", get(summaries))
        .with_state(pool)
}

#[derive(Debug, Deserialize)]
struct PageQuery {
    /// `summary` for the kept summary (step 6); every review otherwise.
    reviews: Option<String>,
}

/// Specifications, price, and reviews in one statement.
async fn page(
    State(pool): State<Pool>,
    Path(id): Path<i64>,
    Query(query): Query<PageQuery>,
) -> Result<Json<CatalogPage>, ApiError> {
    let summary = query.reviews.as_deref() == Some("summary");
    let sql = if summary {
        "SELECT b.title, b.author, b.pages, b.published::text, p.list_cents, p.sale_cents, \
                coalesce(t.ratings, '{}'), coalesce(t.bodies, '{}'), \
                coalesce(s.review_count, 0), coalesce(s.average_rating, 0) \
         FROM books b JOIN prices p ON p.book_id = b.id \
         LEFT JOIN review_summaries s ON s.book_id = b.id \
         LEFT JOIN LATERAL ( \
           SELECT array_agg(rating ORDER BY rating DESC, id) AS ratings, \
                  array_agg(body ORDER BY rating DESC, id) AS bodies \
           FROM (SELECT id, rating, body FROM reviews WHERE book_id = b.id \
                 ORDER BY rating DESC, id LIMIT 3) best) t ON true \
         WHERE b.id = $1"
    } else {
        "SELECT b.title, b.author, b.pages, b.published::text, p.list_cents, p.sale_cents, \
                coalesce(r.ratings, '{}'), coalesce(r.bodies, '{}') \
         FROM books b JOIN prices p ON p.book_id = b.id \
         LEFT JOIN LATERAL (SELECT array_agg(rating) AS ratings, array_agg(body) AS bodies \
                            FROM reviews WHERE book_id = b.id) r ON true \
         WHERE b.id = $1"
    };
    let row = pg::query_opt(&pool, sql, &[&id])
        .await?
        .ok_or(ApiError::NotFound("book"))?;
    let ratings: Vec<i32> = row.get(6);
    let bodies: Vec<String> = row.get(7);
    let listed: Vec<Review> = ratings
        .into_iter()
        .zip(bodies)
        .map(|(rating, body)| Review { rating, body })
        .collect();
    let reviews = if summary {
        Reviews::Summary {
            count: row.get(8),
            average: row.get(9),
            top: listed,
        }
    } else {
        Reviews::All(listed)
    };
    Ok(Json(CatalogPage {
        specs: Specs {
            id,
            title: row.get(0),
            author: row.get(1),
            pages: row.get(2),
            published: row.get(3),
        },
        price: Price {
            book_id: id,
            list_cents: row.get(4),
            sale_cents: row.get(5),
        },
        reviews,
    }))
}

#[derive(Debug, Deserialize)]
struct Ids {
    ids: String,
}

/// Parses `1,2,3`.
pub fn parse_ids(text: &str) -> Result<Vec<i64>, ApiError> {
    text.split(',')
        .filter(|part| !part.trim().is_empty())
        .map(|part| {
            part.trim()
                .parse()
                .map_err(|_| ApiError::BadRequest(format!("{part:?} is not a book id")))
        })
        .collect()
}

/// Title and current price of each book, in the order asked, in one statement.
async fn summaries(
    State(pool): State<Pool>,
    Query(Ids { ids }): Query<Ids>,
) -> Result<Json<Vec<BookSummary>>, ApiError> {
    let ids = parse_ids(&ids)?;
    let rows = pg::query(
        &pool,
        "SELECT b.id, b.title, coalesce(p.sale_cents, p.list_cents) FROM books b \
         JOIN prices p ON p.book_id = b.id WHERE b.id = ANY($1)",
        &[&ids],
    )
    .await?;
    let mut found: HashMap<i64, BookSummary> = rows
        .iter()
        .map(|row| {
            let id = row.get(0);
            (
                id,
                BookSummary {
                    id,
                    title: row.get(1),
                    price_cents: row.get(2),
                },
            )
        })
        .collect();
    ids.iter()
        .map(|id| found.remove(id).ok_or(ApiError::NotFound("book")))
        .collect::<Result<_, _>>()
        .map(Json)
}

async fn specs(State(pool): State<Pool>, Path(id): Path<i64>) -> Result<Json<Specs>, ApiError> {
    let row = pg::query_opt(
        &pool,
        "SELECT title, author, pages, published::text FROM books WHERE id = $1",
        &[&id],
    )
    .await?
    .ok_or(ApiError::NotFound("book"))?;
    Ok(Json(Specs {
        id,
        title: row.get(0),
        author: row.get(1),
        pages: row.get(2),
        published: row.get(3),
    }))
}

async fn price(State(pool): State<Pool>, Path(id): Path<i64>) -> Result<Json<Price>, ApiError> {
    let row = pg::query_opt(
        &pool,
        "SELECT list_cents, sale_cents FROM prices WHERE book_id = $1",
        &[&id],
    )
    .await?
    .ok_or(ApiError::NotFound("price"))?;
    Ok(Json(Price {
        book_id: id,
        list_cents: row.get(0),
        sale_cents: row.get(1),
    }))
}

async fn summary(
    State(pool): State<Pool>,
    Path(id): Path<i64>,
) -> Result<Json<BookSummary>, ApiError> {
    let row = pg::query_opt(
        &pool,
        "SELECT b.title, coalesce(p.sale_cents, p.list_cents) FROM books b \
         JOIN prices p ON p.book_id = b.id WHERE b.id = $1",
        &[&id],
    )
    .await?
    .ok_or(ApiError::NotFound("book"))?;
    Ok(Json(BookSummary {
        id,
        title: row.get(0),
        price_cents: row.get(1),
    }))
}

/// Every review of the book; the caller summarizes them.
async fn reviews(
    State(pool): State<Pool>,
    Path(id): Path<i64>,
) -> Result<Json<Vec<Review>>, ApiError> {
    let rows = pg::query(
        &pool,
        "SELECT rating, body FROM reviews WHERE book_id = $1",
        &[&id],
    )
    .await?;
    Ok(Json(
        rows.iter()
            .map(|row| Review {
                rating: row.get(0),
                body: row.get(1),
            })
            .collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_comma_separated_ids() {
        assert_eq!(parse_ids("3, 1,2,").unwrap(), vec![3, 1, 2]);
        assert!(parse_ids("").unwrap().is_empty());
        assert!(matches!(parse_ids("1,x"), Err(ApiError::BadRequest(_))));
    }
}
