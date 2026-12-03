//! The online bookstore that Latency (Enberg) uses as its running example,
//! built the way the book's examples start and improved one step at a time.
//!
//! Customers browse the front page and product pages, add books to a cart,
//! and check out; checkout writes `Pending` rows to `orders`, and an order
//! processing engine ships them (Latency 5.1). The store runs in one region
//! and its customers are a wide-area round trip away (Latency 3.1).
//!
//! - [`catalog`]: schema, generated data, and the store clock.
//! - [`db`]: the database, one TCP hop away or embedded in-process.
//! - [`services`]: recommendation engine, payments, warehouse, logistics.
//! - [`wan`]: the link between customers and the store.
//! - [`api`], [`front_page`], [`book_page`], [`orders`]: the HTTP API.
//! - [`engine`]: the order processing engine.

pub mod api;
pub mod book_page;
pub mod catalog;
pub mod db;
pub mod engine;
pub mod front_page;
pub mod orders;
pub mod services;
pub mod wan;

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::PathBuf;
    use std::sync::OnceLock;

    /// A generated catalog shared by the tests of one process.
    pub fn database() -> PathBuf {
        static PATH: OnceLock<PathBuf> = OnceLock::new();
        PATH.get_or_init(|| {
            let dir = std::env::temp_dir().join(format!("bookstore-test-{}", std::process::id()));
            std::fs::create_dir_all(&dir).expect("temp dir");
            let path = dir.join("bookstore.db");
            crate::catalog::ensure_database(&path).expect("catalog builds");
            path
        })
        .clone()
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    use crate::api::{self, AppState, Config};
    use crate::book_page::BookPage;
    use crate::catalog::{SALE_BOOK, SALE_STOCK, StoreClock};
    use crate::db::{Calls, Db};
    use crate::orders::{CartItem, Confirmation, OrderRow, Stats};
    use crate::services::{self, Profile, Profiles, Services};

    async fn start_store() -> String {
        let fast = Profile::steady(Duration::from_millis(1));
        let services_addr = services::serve(Profiles {
            recommendations: fast,
            payments: fast,
            warehouse: fast,
            logistics: fast,
        })
        .await
        .expect("services");
        let state = Arc::new(AppState {
            db: Db::local(&crate::test_support::database(), 2, Calls::BlockingPool).expect("db"),
            services: Services::new(services_addr).expect("client"),
            views: Mutex::new(HashMap::new()),
            clock: StoreClock::start(),
            config: Config::default(),
        });
        let addr = api::serve(state, SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("api");
        format!("http://{addr}")
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_purchase_shows_up_in_the_order_history_and_the_stock() {
        let base = start_store().await;
        let http = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("client");
        let before: Stats = http
            .post(format!("{base}/admin/reset"))
            .send()
            .await
            .expect("reset")
            .json()
            .await
            .expect("stats");
        assert_eq!((before.stock, before.sold), (SALE_STOCK, 0));

        let page: BookPage = http
            .get(format!("{base}/books/{SALE_BOOK}"))
            .send()
            .await
            .expect("page")
            .json()
            .await
            .expect("page json");
        assert_eq!(page.recommendations.len(), 5);
        assert!(page.sale_price_cents.is_some());

        let customer = 7;
        http.post(format!("{base}/cart/{customer}/items"))
            .json(&CartItem {
                book_id: SALE_BOOK,
                quantity: 2,
            })
            .send()
            .await
            .expect("add to cart")
            .error_for_status()
            .expect("added");
        let confirmation: Confirmation = http
            .post(format!("{base}/checkout/{customer}"))
            .send()
            .await
            .expect("checkout")
            .json()
            .await
            .expect("confirmation");
        assert_eq!(confirmation.order_ids.len(), 1);

        let history: Vec<OrderRow> = http
            .get(format!("{base}/customers/{customer}/orders"))
            .send()
            .await
            .expect("history")
            .json()
            .await
            .expect("history json");
        assert_eq!(history[0].order_id, confirmation.order_ids[0]);
        assert_eq!(history[0].status, "Pending");

        let after: Stats = http
            .get(format!("{base}/admin/stats"))
            .send()
            .await
            .expect("stats")
            .json()
            .await
            .expect("stats json");
        assert_eq!(
            (after.stock, after.sold, after.stock_drift),
            (SALE_STOCK - 2, 2, 0)
        );

        let empty = http
            .post(format!("{base}/checkout/{customer}"))
            .send()
            .await
            .expect("second checkout");
        assert_eq!(empty.status(), reqwest::StatusCode::CONFLICT);
    }
}
