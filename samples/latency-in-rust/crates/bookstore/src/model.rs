//! Data the services exchange as JSON, and the store's constants.

use serde::{Deserialize, Serialize};

pub const BOOKS: i64 = 20_000;
pub const CUSTOMERS: i64 = 10_000;
/// A new release on sale: the hot product of Latency 5.5.2.
pub const SALE_BOOK: i64 = 4_242;
pub const SALE_STOCK: i64 = 50;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Specs {
    pub id: i64,
    pub title: String,
    pub author: String,
    pub pages: i32,
    pub published: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Price {
    pub book_id: i64,
    pub list_cents: i64,
    pub sale_cents: Option<i64>,
}

impl Price {
    /// What a customer pays now.
    pub fn current(&self) -> i64 {
        self.sale_cents.unwrap_or(self.list_cents)
    }
}

/// Title and current price, for lists of books.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BookSummary {
    pub id: i64,
    pub title: String,
    pub price_cents: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Review {
    pub rating: i32,
    pub body: String,
}

/// A book's specifications, price, and reviews, from one catalog call.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CatalogPage {
    pub specs: Specs,
    pub price: Price,
    pub reviews: Reviews,
}

/// A book's reviews as the catalog sends them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reviews {
    /// Every review, for the caller to summarize.
    All(Vec<Review>),
    /// Count, mean rating, and the three best, kept by the catalog (step 6).
    Summary {
        count: i64,
        average: f64,
        top: Vec<Review>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Stock {
    pub book_id: i64,
    pub stock: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct StockLevel {
    pub book_id: i64,
    pub stock: i64,
    pub initial_stock: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Customer {
    pub id: i64,
    pub name: String,
    pub address: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CartItem {
    pub book_id: i64,
    pub quantity: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NewOrder {
    pub customer: i64,
    pub lines: Vec<CartItem>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Placed {
    pub order_ids: Vec<i64>,
    /// Step 3: where the primary's write-ahead log stood after the order
    /// committed. A replica that has replayed this far shows the order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lsn: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OrderRow {
    pub order_id: i64,
    pub book_id: i64,
    pub quantity: i64,
    pub status: String,
    pub created_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BestSeller {
    pub book_id: i64,
    pub sold: i64,
}

/// Sales of one book since the last reset.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Sold {
    pub book_id: i64,
    pub sold: i64,
    pub pending_orders: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Payment {
    pub customer: i64,
    pub amount_cents: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Authorization {
    pub authorized: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Shipment {
    pub order_ids: Vec<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct DeliveryEstimate {
    pub days: u32,
}

/// What a measurement checks after a run: whether the sale book was oversold
/// and whether its stock still matches the orders placed.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Stats {
    pub sale_book: i64,
    pub initial_stock: i64,
    pub stock: i64,
    pub sold: i64,
    /// Copies sold beyond the initial stock.
    pub oversold: i64,
    /// Stock minus what the orders imply; positive when decrements were lost.
    pub stock_drift: i64,
    pub pending_orders: i64,
}

impl Stats {
    pub fn new(level: StockLevel, sold: Sold) -> Self {
        Self {
            sale_book: level.book_id,
            initial_stock: level.initial_stock,
            stock: level.stock,
            sold: sold.sold,
            oversold: (sold.sold - level.initial_stock).max(0),
            stock_drift: level.stock - (level.initial_stock - sold.sold),
            pending_orders: sold.pending_orders,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_count_lost_decrements_as_drift() {
        // 50 in stock, 59 sold, stock reads 0: nine decrements were lost.
        let level = StockLevel {
            book_id: SALE_BOOK,
            stock: 0,
            initial_stock: 50,
        };
        let sold = Sold {
            book_id: SALE_BOOK,
            sold: 59,
            pending_orders: 0,
        };
        let stats = Stats::new(level, sold);
        assert_eq!((stats.oversold, stats.stock_drift), (9, 9));
    }
}
