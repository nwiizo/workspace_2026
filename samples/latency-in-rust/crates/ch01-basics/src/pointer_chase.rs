//! Dependent loads over a working set of a chosen size.
//!
//! Each node fills one cache line and stores the index of the next node.
//! Because every load needs the previous result, the CPU cannot overlap
//! them, and the time per load approaches the access latency of whichever
//! level of the memory hierarchy holds the working set.

use std::hint::black_box;
use std::time::Instant;

use rand::Rng;

/// `hw.cachelinesize` on the Apple M3 used for these runs reports 128 bytes.
pub const LINE_BYTES: usize = 128;

#[repr(C, align(128))]
#[derive(Clone, Copy)]
struct Node {
    next: usize,
}

const _: () = assert!(size_of::<Node>() == LINE_BYTES);

/// Order in which the chase visits cache lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Order {
    /// A random single cycle, so hardware prefetchers cannot guess the next line.
    Random,
    /// Line `i` points to line `i + 1`, a pattern prefetchers recognize.
    Sequential,
}

/// A cyclic chain of cache-line nodes.
pub struct Chain {
    nodes: Vec<Node>,
}

impl Chain {
    /// Builds a chain covering `bytes` (rounded down to whole lines, at least two).
    pub fn new(bytes: usize, order: Order, rng: &mut impl Rng) -> Self {
        let lines = (bytes / LINE_BYTES).max(2);
        let next = match order {
            Order::Random => single_cycle(lines, rng),
            Order::Sequential => (0..lines).map(|line| (line + 1) % lines).collect(),
        };
        Self {
            nodes: next.into_iter().map(|next| Node { next }).collect(),
        }
    }

    pub fn lines(&self) -> usize {
        self.nodes.len()
    }

    /// Follows `steps` links from node 0 and returns the node reached.
    pub fn chase(&self, steps: usize) -> usize {
        let mut index = 0;
        for _ in 0..steps {
            index = self.nodes[index].next;
        }
        index
    }

    /// Average nanoseconds per dependent load over `steps` loads, after one warm-up lap.
    ///
    /// Returned as `f64` because L1 hits take about one nanosecond, which a
    /// `Duration` divided by the step count would truncate.
    pub fn nanos_per_load(&self, steps: usize) -> f64 {
        black_box(self.chase(self.lines()));
        let start = Instant::now();
        black_box(self.chase(black_box(steps)));
        start.elapsed().as_nanos() as f64 / steps.max(1) as f64
    }
}

/// Sattolo's algorithm: a uniformly random permutation with exactly one cycle,
/// so a chase from any node visits every node before repeating.
fn single_cycle(len: usize, rng: &mut impl Rng) -> Vec<usize> {
    let mut next: Vec<usize> = (0..len).collect();
    for i in (1..len).rev() {
        let j = rng.random_range(0..i);
        next.swap(i, j);
    }
    next
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::SeedableRng;
    use rand::rngs::StdRng;

    fn cycle_length(chain: &Chain) -> usize {
        let mut index = chain.nodes[0].next;
        let mut steps = 1;
        while index != 0 {
            index = chain.nodes[index].next;
            steps += 1;
        }
        steps
    }

    #[test]
    fn random_chain_is_one_cycle_over_every_line() {
        let mut rng = StdRng::seed_from_u64(1);
        for bytes in [256, 4096, 1 << 20] {
            let chain = Chain::new(bytes, Order::Random, &mut rng);
            assert_eq!(chain.lines(), bytes / LINE_BYTES);
            assert_eq!(cycle_length(&chain), chain.lines());
        }
    }

    #[test]
    fn sequential_chain_wraps_around() {
        let mut rng = StdRng::seed_from_u64(1);
        let chain = Chain::new(4 * LINE_BYTES, Order::Sequential, &mut rng);
        assert_eq!(chain.chase(3), 3);
        assert_eq!(chain.chase(4), 0);
    }
}
