//! Step 5 (Latency chapter 6): a cache-aside cache in the storefront.
//!
//! Catalog pages and book summaries stay for 60 s, the best-seller list for
//! 10 s. Concurrent misses for the same book wait for one fetch instead of
//! each asking the catalog (`try_get_with`). Stock and recommendations are
//! always fetched: the stock changes with every purchase, and real
//! recommendations depend on the customer.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use moka::future::Cache;

use crate::error::ApiError;
use crate::model::{BOOKS, BestSeller, BookSummary, CatalogPage};

pub struct Caches {
    pages: Cache<i64, Arc<CatalogPage>>,
    summaries: Cache<i64, BookSummary>,
    best_sellers: Cache<(), Arc<Vec<BestSeller>>>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl Default for Caches {
    fn default() -> Self {
        let books = u64::try_from(BOOKS).unwrap_or(u64::MAX);
        Self {
            pages: Cache::builder()
                .max_capacity(books)
                .time_to_live(Duration::from_secs(60))
                .build(),
            summaries: Cache::builder()
                .max_capacity(books)
                .time_to_live(Duration::from_secs(60))
                .build(),
            best_sellers: Cache::builder()
                .max_capacity(1)
                .time_to_live(Duration::from_secs(10))
                .build(),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        }
    }
}

impl Caches {
    pub async fn page<F>(&self, id: i64, fetch: F) -> Result<Arc<CatalogPage>, ApiError>
    where
        F: Future<Output = Result<CatalogPage, ApiError>>,
    {
        cached(&self.pages, id, async { fetch.await.map(Arc::new) }, self).await
    }

    pub async fn best_sellers<F>(&self, fetch: F) -> Result<Arc<Vec<BestSeller>>, ApiError>
    where
        F: Future<Output = Result<Vec<BestSeller>, ApiError>>,
    {
        cached(
            &self.best_sellers,
            (),
            async { fetch.await.map(Arc::new) },
            self,
        )
        .await
    }

    /// Summaries of `ids` in order: cached ones as they are, the rest with
    /// one call to `fetch`.
    pub async fn summaries<F, Fut>(
        &self,
        ids: &[i64],
        fetch: F,
    ) -> Result<Vec<BookSummary>, ApiError>
    where
        F: FnOnce(Vec<i64>) -> Fut,
        Fut: Future<Output = Result<Vec<BookSummary>, ApiError>>,
    {
        let mut found = Vec::with_capacity(ids.len());
        let mut missing = Vec::new();
        for &id in ids {
            let summary = self.summaries.get(&id).await;
            self.count(summary.is_some());
            if summary.is_none() {
                missing.push(id);
            }
            found.push(summary);
        }
        if missing.is_empty() {
            return Ok(found.into_iter().flatten().collect());
        }
        let mut fetched = fetch(missing).await?.into_iter();
        let mut summaries = Vec::with_capacity(ids.len());
        for slot in found {
            let summary = match slot {
                Some(summary) => summary,
                None => {
                    let summary = fetched.next().ok_or(ApiError::NotFound("book summary"))?;
                    self.summaries.insert(summary.id, summary.clone()).await;
                    summary
                }
            };
            summaries.push(summary);
        }
        Ok(summaries)
    }

    /// Lookups that found an entry and lookups that had to fetch, since the last reset.
    pub fn counts(&self) -> (u64, u64) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
        )
    }

    /// Empties the cache before a measurement, so every run starts cold.
    pub fn clear(&self) {
        self.pages.invalidate_all();
        self.summaries.invalidate_all();
        self.best_sellers.invalidate_all();
        self.hits.store(0, Ordering::Relaxed);
        self.misses.store(0, Ordering::Relaxed);
    }

    fn count(&self, hit: bool) {
        let counter = if hit { &self.hits } else { &self.misses };
        counter.fetch_add(1, Ordering::Relaxed);
    }
}

async fn cached<K, V, F>(
    cache: &Cache<K, V>,
    key: K,
    fetch: F,
    caches: &Caches,
) -> Result<V, ApiError>
where
    K: std::hash::Hash + Eq + Send + Sync + Clone + 'static,
    V: Clone + Send + Sync + 'static,
    F: Future<Output = Result<V, ApiError>>,
{
    if let Some(value) = cache.get(&key).await {
        caches.count(true);
        return Ok(value);
    }
    caches.count(false);
    cache
        .try_get_with(key, fetch)
        .await
        .map_err(ApiError::Shared)
}
