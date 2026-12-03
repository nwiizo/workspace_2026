//! Page views per book and the viewed book's rank among all books.
//!
//! The baseline is the shared counter of Latency 8.1: one map behind one
//! lock, and the rank computed by scanning every entry while holding it.
//! Step 7 gives each book its own atomic counter and ranks against a sorted
//! snapshot of the counts that a background task refreshes every second, so
//! no page waits for another; the rank is up to a second old.
//!
//! Both record how long counting took, to show whether the lock was waited on.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError, RwLock};
use std::time::Instant;

use crate::model::BOOKS;

enum Counts {
    Locked(Mutex<HashMap<i64, u64>>),
    LockFree {
        /// Index `id - 1`.
        counts: Vec<AtomicU64>,
        /// Every nonzero count, largest first.
        ranking: RwLock<Vec<u64>>,
    },
}

pub struct Views {
    counts: Counts,
    counted: AtomicU64,
    total_ns: AtomicU64,
    max_ns: AtomicU64,
}

/// How long counting a view took, since the last reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ViewTiming {
    pub counted: u64,
    pub mean_ns: u64,
    pub max_ns: u64,
}

impl Views {
    pub fn locked() -> Self {
        Self::with(Counts::Locked(Mutex::new(HashMap::new())))
    }

    pub fn lock_free() -> Self {
        let books = usize::try_from(BOOKS).unwrap_or(0);
        Self::with(Counts::LockFree {
            counts: (0..books).map(|_| AtomicU64::new(0)).collect(),
            ranking: RwLock::new(Vec::new()),
        })
    }

    fn with(counts: Counts) -> Self {
        Self {
            counts,
            counted: AtomicU64::new(0),
            total_ns: AtomicU64::new(0),
            max_ns: AtomicU64::new(0),
        }
    }

    pub fn is_lock_free(&self) -> bool {
        matches!(self.counts, Counts::LockFree { .. })
    }

    /// Counts a view of `id` and returns its rank (1 for the most viewed).
    pub fn count(&self, id: i64) -> usize {
        let started = Instant::now();
        let rank = match &self.counts {
            Counts::Locked(views) => {
                // A poisoned lock still holds valid counts; keep counting.
                let mut views = views.lock().unwrap_or_else(PoisonError::into_inner);
                let count = {
                    let entry = views.entry(id).or_insert(0);
                    *entry += 1;
                    *entry
                };
                views.values().filter(|&&other| other > count).count() + 1
            }
            Counts::LockFree { counts, ranking } => {
                let slot = usize::try_from(id - 1).ok().and_then(|i| counts.get(i));
                let count = slot.map_or(0, |c| c.fetch_add(1, Ordering::Relaxed) + 1);
                let ranking = ranking.read().unwrap_or_else(PoisonError::into_inner);
                ranking.partition_point(|&other| other > count) + 1
            }
        };
        let ns = u64::try_from(started.elapsed().as_nanos()).unwrap_or(u64::MAX);
        self.counted.fetch_add(1, Ordering::Relaxed);
        self.total_ns.fetch_add(ns, Ordering::Relaxed);
        self.max_ns.fetch_max(ns, Ordering::Relaxed);
        rank
    }

    /// Step 7: sorts a snapshot of the counts for ranking. Does nothing for
    /// the locked counter.
    pub fn refresh(&self) {
        let Counts::LockFree { counts, ranking } = &self.counts else {
            return;
        };
        let mut snapshot: Vec<u64> = counts
            .iter()
            .map(|c| c.load(Ordering::Relaxed))
            .filter(|&c| c > 0)
            .collect();
        snapshot.sort_unstable_by(|a, b| b.cmp(a));
        *ranking.write().unwrap_or_else(PoisonError::into_inner) = snapshot;
    }

    pub fn timing(&self) -> ViewTiming {
        let counted = self.counted.load(Ordering::Relaxed);
        ViewTiming {
            counted,
            mean_ns: self.total_ns.load(Ordering::Relaxed) / counted.max(1),
            max_ns: self.max_ns.load(Ordering::Relaxed),
        }
    }

    /// Forgets every view and the timings before a measurement.
    pub fn clear(&self) {
        match &self.counts {
            Counts::Locked(views) => views.lock().unwrap_or_else(PoisonError::into_inner).clear(),
            Counts::LockFree { counts, ranking } => {
                counts.iter().for_each(|c| c.store(0, Ordering::Relaxed));
                ranking
                    .write()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clear();
            }
        }
        self.counted.store(0, Ordering::Relaxed);
        self.total_ns.store(0, Ordering::Relaxed);
        self.max_ns.store(0, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_counters_rank_the_most_viewed_first() {
        for views in [Views::locked(), Views::lock_free()] {
            for _ in 0..3 {
                views.count(7);
            }
            views.count(9);
            views.refresh();
            // Book 9 has one view; book 7 has three, so 9 ranks second.
            assert_eq!(views.count(9), 2);
            assert_eq!(views.timing().counted, 5);
            views.clear();
            assert_eq!(views.timing().counted, 0);
        }
    }
}
