//! Key-range and key-hash partitioning (section 5.2.1).

use std::hash::{DefaultHasher, Hash, Hasher};

/// Range partitioning: equal-width key ranges over `0..key_space`.
pub fn by_range(key: u64, key_space: u64, partitions: usize) -> usize {
    let width = key_space.div_ceil(partitions as u64).max(1);
    ((key / width) as usize).min(partitions - 1)
}

/// Hash partitioning with the standard library's SipHash (fixed keys).
pub fn by_hash(key: u64, partitions: usize) -> usize {
    let mut hasher = DefaultHasher::new();
    key.hash(&mut hasher);
    (hasher.finish() % partitions as u64) as usize
}

/// Share of `keys` that land on each partition.
pub fn shares(keys: impl IntoIterator<Item = usize>, partitions: usize) -> Vec<f64> {
    let mut counts = vec![0usize; partitions];
    let mut total = 0usize;
    for partition in keys {
        counts[partition] += 1;
        total += 1;
    }
    counts
        .into_iter()
        .map(|c| c as f64 / total.max(1) as f64)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_partitions_split_the_key_space_evenly() {
        assert_eq!(by_range(0, 100, 4), 0);
        assert_eq!(by_range(24, 100, 4), 0);
        assert_eq!(by_range(25, 100, 4), 1);
        assert_eq!(by_range(99, 100, 4), 3);
    }

    #[test]
    fn hash_partitioning_spreads_consecutive_keys() {
        let share = shares((0..80_000u64).map(|k| by_hash(k, 8)), 8);
        assert!(share.iter().all(|&s| (s - 0.125).abs() < 0.01), "{share:?}");
    }
}
