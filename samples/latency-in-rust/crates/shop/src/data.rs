//! Catalog schema and generated data.
//!
//! 20,000 products, an inventory row each, and 5 to 40 reviews per product
//! (about 450,000 reviews) with a short text body.

use std::path::Path;

use rusqlite::{Connection, params};

pub const PRODUCTS: u64 = 20_000;

/// Reviews generated for `product`: 5 to 40, varying by id.
pub fn review_count(product: u64) -> u64 {
    5 + (product * 13) % 36
}

/// Creates and fills the database at `path` unless it already holds the catalog.
pub fn ensure_database(path: &Path) -> rusqlite::Result<()> {
    let mut conn = Connection::open(path)?;
    // Several shop processes may start at once against the same file.
    conn.busy_timeout(std::time::Duration::from_secs(10))?;
    let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        conn.pragma_update(None, "journal_mode", "WAL")?;
    }
    let ready: bool = conn
        .query_row(
            "SELECT count(*) = 1 FROM sqlite_master WHERE type = 'table' AND name = 'catalog_ready'",
            [],
            |row| row.get(0),
        )
        .unwrap_or(false);
    if ready {
        return Ok(());
    }
    conn.execute_batch(
        "DROP TABLE IF EXISTS products; DROP TABLE IF EXISTS inventory;
         DROP TABLE IF EXISTS reviews; DROP TABLE IF EXISTS orders;
         CREATE TABLE products (id INTEGER PRIMARY KEY, name TEXT NOT NULL, price_cents INTEGER NOT NULL);
         CREATE TABLE inventory (product_id INTEGER PRIMARY KEY, stock INTEGER NOT NULL);
         CREATE TABLE reviews (id INTEGER PRIMARY KEY, product_id INTEGER NOT NULL,
                               rating INTEGER NOT NULL, body TEXT NOT NULL);
         CREATE INDEX reviews_by_product ON reviews (product_id);
         CREATE TABLE orders (id INTEGER PRIMARY KEY, product_id INTEGER NOT NULL,
                              quantity INTEGER NOT NULL, created_ms INTEGER NOT NULL);",
    )?;
    let tx = conn.transaction()?;
    {
        let mut product = tx.prepare("INSERT INTO products VALUES (?1, ?2, ?3)")?;
        let mut stock = tx.prepare("INSERT INTO inventory VALUES (?1, ?2)")?;
        let mut review =
            tx.prepare("INSERT INTO reviews (product_id, rating, body) VALUES (?1, ?2, ?3)")?;
        for id in 1..=PRODUCTS {
            // SQLite integers are signed; every generated value fits in i64.
            let key = id as i64;
            product.execute(params![
                key,
                format!("Product {id}"),
                (500 + (id * 37) % 20_000) as i64
            ])?;
            stock.execute(params![key, (10 + (id * 7) % 500) as i64])?;
            for n in 0..review_count(id) {
                let rating = 1 + (id + n * 3) % 5;
                review.execute(params![
                    key,
                    rating as i64,
                    format!(
                        "Review {n} of product {id}: rated {rating} out of 5 after a week of use."
                    )
                ])?;
            }
        }
    }
    tx.execute_batch("CREATE TABLE catalog_ready (done INTEGER)")?;
    tx.commit()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn review_counts_stay_in_range() {
        assert!((1..=PRODUCTS).all(|id| (5..=40).contains(&review_count(id))));
    }
}
