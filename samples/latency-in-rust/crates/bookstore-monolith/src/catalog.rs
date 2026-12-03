//! The bookstore's schema and generated data.
//!
//! Books, their prices and stock, about 450,000 reviews, 10,000 customers,
//! carts, and an `orders` table shaped like the one in Latency 5.1
//! (order id, customer id, product id, status). Ninety days of shipped orders
//! are generated so that the front page's best-seller query has history to
//! scan. Order times use the [`StoreClock`]: generated history lies before
//! zero and orders placed while the server runs come after it.

use std::path::Path;
use std::time::{Duration, Instant};

use rand::rngs::StdRng;
use rand::{Rng, SeedableRng};
use rusqlite::{Connection, params};

pub const BOOKS: u64 = 20_000;
pub const CUSTOMERS: u64 = 10_000;
/// A new release on sale: the hot product of Latency 5.5.2.
pub const SALE_BOOK: u64 = 4_242;
pub const SALE_STOCK: i64 = 50;
pub const HISTORY_ORDERS: u64 = 100_000;
pub const HISTORY_DAYS: i64 = 90;
pub const DAY_MS: i64 = 86_400_000;

/// Milliseconds on the store's clock: zero when the server started.
#[derive(Debug, Clone, Copy)]
pub struct StoreClock {
    started: Instant,
}

impl StoreClock {
    pub fn start() -> Self {
        Self {
            started: Instant::now(),
        }
    }

    pub fn now_ms(&self) -> i64 {
        i64::try_from(self.started.elapsed().as_millis()).unwrap_or(i64::MAX)
    }
}

/// Reviews generated for `book`: 5 to 40, varying by id.
pub fn review_count(book: u64) -> u64 {
    5 + (book * 13) % 36
}

/// Stock each book starts with, restored by [`reset`].
pub fn initial_stock(book: u64) -> i64 {
    if book == SALE_BOOK {
        SALE_STOCK
    } else {
        // Every generated value fits in i64.
        (500 + (book * 7) % 500) as i64
    }
}

/// Creates and fills the database at `path` unless it already holds the catalog.
pub fn ensure_database(path: &Path) -> rusqlite::Result<()> {
    let mut conn = Connection::open(path)?;
    // Several store processes may start at once against the same file.
    conn.busy_timeout(Duration::from_secs(30))?;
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
        "DROP TABLE IF EXISTS books; DROP TABLE IF EXISTS prices; DROP TABLE IF EXISTS inventory;
         DROP TABLE IF EXISTS reviews; DROP TABLE IF EXISTS customers;
         DROP TABLE IF EXISTS cart_items; DROP TABLE IF EXISTS orders; DROP TABLE IF EXISTS history;
         CREATE TABLE books (id INTEGER PRIMARY KEY, title TEXT NOT NULL, author TEXT NOT NULL,
                             pages INTEGER NOT NULL, published TEXT NOT NULL);
         CREATE TABLE prices (book_id INTEGER PRIMARY KEY, list_cents INTEGER NOT NULL,
                              sale_cents INTEGER);
         CREATE TABLE inventory (book_id INTEGER PRIMARY KEY, stock INTEGER NOT NULL,
                                 initial_stock INTEGER NOT NULL);
         CREATE TABLE reviews (id INTEGER PRIMARY KEY, book_id INTEGER NOT NULL,
                               rating INTEGER NOT NULL, body TEXT NOT NULL);
         CREATE INDEX reviews_by_book ON reviews (book_id);
         CREATE TABLE customers (id INTEGER PRIMARY KEY, name TEXT NOT NULL, address TEXT NOT NULL);
         CREATE TABLE cart_items (customer_id INTEGER NOT NULL, book_id INTEGER NOT NULL,
                                  quantity INTEGER NOT NULL, PRIMARY KEY (customer_id, book_id));
         -- No secondary indexes: finding a customer's orders or the pending ones scans the table.
         CREATE TABLE orders (order_id INTEGER PRIMARY KEY, customer_id INTEGER NOT NULL,
                              book_id INTEGER NOT NULL, quantity INTEGER NOT NULL,
                              status TEXT NOT NULL, created_ms INTEGER NOT NULL);
         CREATE TABLE history (last_order_id INTEGER NOT NULL);",
    )?;
    let tx = conn.transaction()?;
    {
        let mut book = tx.prepare("INSERT INTO books VALUES (?1, ?2, ?3, ?4, ?5)")?;
        let mut price = tx.prepare("INSERT INTO prices VALUES (?1, ?2, ?3)")?;
        let mut stock = tx.prepare("INSERT INTO inventory VALUES (?1, ?2, ?2)")?;
        let mut review =
            tx.prepare("INSERT INTO reviews (book_id, rating, body) VALUES (?1, ?2, ?3)")?;
        for id in 1..=BOOKS {
            // SQLite integers are signed; every generated value fits in i64.
            let key = id as i64;
            book.execute(params![
                key,
                format!("Book {id}"),
                format!("Author {}", id % 3_000),
                (120 + (id * 17) % 800) as i64,
                format!("20{:02}-{:02}-01", 10 + id % 16, 1 + id % 12),
            ])?;
            let list = (900 + (id * 37) % 4_000) as i64;
            let sale = (id == SALE_BOOK).then_some(list * 7 / 10);
            price.execute(params![key, list, sale])?;
            stock.execute(params![key, initial_stock(id)])?;
            for n in 0..review_count(id) {
                let rating = 1 + (id + n * 3) % 5;
                review.execute(params![
                    key,
                    rating as i64,
                    format!(
                        "Review {n} of book {id}: rated {rating} out of 5 after a week of reading."
                    )
                ])?;
            }
        }
        let mut customer = tx.prepare("INSERT INTO customers VALUES (?1, ?2, ?3)")?;
        for id in 1..=CUSTOMERS {
            customer.execute(params![
                id as i64,
                format!("Customer {id}"),
                format!("{}-{} Chiyoda, Tokyo", 1 + id % 9, 1 + id % 30),
            ])?;
        }
        let mut order = tx.prepare(
            "INSERT INTO orders (customer_id, book_id, quantity, status, created_ms)
             VALUES (?1, ?2, ?3, 'Shipped', ?4)",
        )?;
        let mut rng = StdRng::seed_from_u64(42);
        for _ in 0..HISTORY_ORDERS {
            // Cubing a uniform draw skews sales toward low ids, like a best-seller list.
            let u: f64 = rng.random();
            let book = 1 + ((BOOKS as f64) * u * u * u) as u64;
            order.execute(params![
                rng.random_range(1..=CUSTOMERS) as i64,
                book.min(BOOKS) as i64,
                rng.random_range(1..=2_i64),
                -rng.random_range(1..HISTORY_DAYS * DAY_MS),
            ])?;
        }
    }
    tx.execute_batch(
        "INSERT INTO history SELECT max(order_id) FROM orders;
         CREATE TABLE catalog_ready (done INTEGER);",
    )?;
    tx.commit()
}

/// Statements that return the store to its generated state: no orders placed
/// since startup, empty carts, and every book at its initial stock.
pub const RESET: [&str; 3] = [
    "DELETE FROM orders WHERE order_id > (SELECT last_order_id FROM history)",
    "DELETE FROM cart_items",
    "UPDATE inventory SET stock = initial_stock WHERE stock <> initial_stock",
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_values_stay_in_range() {
        assert!((1..=BOOKS).all(|id| (5..=40).contains(&review_count(id))));
        assert!((1..=BOOKS).all(|id| initial_stock(id) >= 500 || id == SALE_BOOK));
        assert_eq!(initial_stock(SALE_BOOK), SALE_STOCK);
    }
}
