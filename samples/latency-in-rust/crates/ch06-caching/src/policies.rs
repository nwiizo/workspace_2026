//! LRU, LFU, FIFO, FIFO with reinsertion, and SIEVE (section 6.6).
//!
//! Each policy answers one question per access: was the key cached? A miss
//! inserts the key, evicting one entry when the cache is full.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};

pub trait Policy {
    fn name(&self) -> &'static str;
    /// Accesses `key`; returns true on a hit.
    fn access(&mut self, key: u64) -> bool;
}

/// Least recently used: evict the entry untouched for the longest time.
pub struct Lru {
    capacity: usize,
    tick: u64,
    last_used: HashMap<u64, u64>,
    by_age: BTreeMap<u64, u64>,
}

impl Lru {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            tick: 0,
            last_used: HashMap::new(),
            by_age: BTreeMap::new(),
        }
    }
}

impl Policy for Lru {
    fn name(&self) -> &'static str {
        "LRU"
    }
    fn access(&mut self, key: u64) -> bool {
        self.tick += 1;
        if let Some(old) = self.last_used.insert(key, self.tick) {
            self.by_age.remove(&old);
            self.by_age.insert(self.tick, key);
            return true;
        }
        if self.last_used.len() > self.capacity
            && let Some((_, victim)) = self.by_age.pop_first()
        {
            self.last_used.remove(&victim);
        }
        self.by_age.insert(self.tick, key);
        false
    }
}

/// Least frequently used: evict the entry with the fewest accesses, oldest first.
pub struct Lfu {
    capacity: usize,
    tick: u64,
    stats: HashMap<u64, (u64, u64)>,
    order: BTreeSet<(u64, u64, u64)>,
}

impl Lfu {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            tick: 0,
            stats: HashMap::new(),
            order: BTreeSet::new(),
        }
    }

    /// Sets an entry's access count, as in figure 6.8.
    pub fn seed(&mut self, key: u64, count: u64) {
        self.tick += 1;
        self.stats.insert(key, (count, self.tick));
        self.order.insert((count, self.tick, key));
    }
}

impl Policy for Lfu {
    fn name(&self) -> &'static str {
        "LFU"
    }
    fn access(&mut self, key: u64) -> bool {
        self.tick += 1;
        if let Some((count, since)) = self.stats.get(&key).copied() {
            self.order.remove(&(count, since, key));
            self.order.insert((count + 1, since, key));
            self.stats.insert(key, (count + 1, since));
            return true;
        }
        if self.stats.len() >= self.capacity
            && let Some((_, _, victim)) = self.order.pop_first()
        {
            self.stats.remove(&victim);
        }
        self.stats.insert(key, (1, self.tick));
        self.order.insert((1, self.tick, key));
        false
    }
}

/// First in, first out: evict in insertion order, ignoring hits.
pub struct Fifo {
    capacity: usize,
    queue: VecDeque<u64>,
    present: HashSet<u64>,
}

impl Fifo {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            queue: VecDeque::new(),
            present: HashSet::new(),
        }
    }
}

impl Policy for Fifo {
    fn name(&self) -> &'static str {
        "FIFO"
    }
    fn access(&mut self, key: u64) -> bool {
        if self.present.contains(&key) {
            return true;
        }
        if self.queue.len() >= self.capacity
            && let Some(victim) = self.queue.pop_front()
        {
            self.present.remove(&victim);
        }
        self.queue.push_back(key);
        self.present.insert(key);
        false
    }
}

/// FIFO with reinsertion (CLOCK): an entry hit since it was last examined is
/// moved to the back of the queue instead of being evicted.
pub struct FifoReinsertion {
    capacity: usize,
    queue: VecDeque<u64>,
    visited: HashMap<u64, bool>,
}

impl FifoReinsertion {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            queue: VecDeque::new(),
            visited: HashMap::new(),
        }
    }
}

impl Policy for FifoReinsertion {
    fn name(&self) -> &'static str {
        "FIFO+reinsertion"
    }
    fn access(&mut self, key: u64) -> bool {
        if let Some(seen) = self.visited.get_mut(&key) {
            *seen = true;
            return true;
        }
        while self.queue.len() >= self.capacity {
            let Some(front) = self.queue.pop_front() else {
                break;
            };
            match self.visited.get_mut(&front) {
                Some(seen) if *seen => {
                    *seen = false;
                    self.queue.push_back(front);
                }
                _ => {
                    self.visited.remove(&front);
                }
            }
        }
        self.queue.push_back(key);
        self.visited.insert(key, false);
        false
    }
}

const NIL: usize = usize::MAX;

struct Node {
    key: u64,
    visited: bool,
    /// Toward the head (newer entries).
    newer: usize,
    /// Toward the tail (older entries).
    older: usize,
}

/// SIEVE: FIFO order, a visited bit, and a hand that sweeps from the tail
/// toward the head. Visited entries keep their position; the first unvisited
/// entry the hand finds is evicted.
pub struct Sieve {
    capacity: usize,
    nodes: Vec<Node>,
    free: Vec<usize>,
    index: HashMap<u64, usize>,
    head: usize,
    tail: usize,
    hand: usize,
}

impl Sieve {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            nodes: Vec::new(),
            free: Vec::new(),
            index: HashMap::new(),
            head: NIL,
            tail: NIL,
            hand: NIL,
        }
    }

    /// Keys from newest to oldest.
    pub fn keys(&self) -> Vec<u64> {
        let mut out = Vec::new();
        let mut at = self.head;
        while at != NIL {
            out.push(self.nodes[at].key);
            at = self.nodes[at].older;
        }
        out
    }

    fn evict(&mut self) {
        let mut at = if self.hand == NIL {
            self.tail
        } else {
            self.hand
        };
        while at != NIL && self.nodes[at].visited {
            self.nodes[at].visited = false;
            at = if self.nodes[at].newer == NIL {
                self.tail
            } else {
                self.nodes[at].newer
            };
        }
        if at == NIL {
            return;
        }
        self.hand = self.nodes[at].newer;
        let Node {
            newer, older, key, ..
        } = self.nodes[at];
        if newer == NIL {
            self.head = older
        } else {
            self.nodes[newer].older = older
        }
        if older == NIL {
            self.tail = newer
        } else {
            self.nodes[older].newer = newer
        }
        self.index.remove(&key);
        self.free.push(at);
    }
}

impl Policy for Sieve {
    fn name(&self) -> &'static str {
        "SIEVE"
    }
    fn access(&mut self, key: u64) -> bool {
        if let Some(&at) = self.index.get(&key) {
            self.nodes[at].visited = true;
            return true;
        }
        if self.index.len() >= self.capacity {
            self.evict();
        }
        let node = Node {
            key,
            visited: false,
            newer: NIL,
            older: self.head,
        };
        let at = match self.free.pop() {
            Some(slot) => {
                self.nodes[slot] = node;
                slot
            }
            None => {
                self.nodes.push(node);
                self.nodes.len() - 1
            }
        };
        if self.head != NIL {
            self.nodes[self.head].newer = at;
        }
        self.head = at;
        if self.tail == NIL {
            self.tail = at;
        }
        self.index.insert(key, at);
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: u64 = 1;
    const B: u64 = 2;
    const C: u64 = 3;
    const D: u64 = 4;

    #[test]
    fn lru_follows_figure_6_7() {
        let mut lru = Lru::new(3);
        for key in [C, B, A] {
            lru.access(key);
        }
        assert!(lru.access(A));
        assert!(lru.access(C));
        assert!(!lru.access(D)); // evicts B, the least recently used
        assert!(lru.access(A) && lru.access(C) && lru.access(D));
        assert!(!lru.access(B));
    }

    #[test]
    fn lfu_follows_figure_6_8() {
        let mut lfu = Lfu::new(3);
        lfu.seed(A, 5);
        lfu.seed(B, 2);
        lfu.seed(C, 10);
        assert!(lfu.access(A));
        assert!(lfu.access(C));
        assert!(!lfu.access(D)); // evicts B, the least frequently used
        assert!(!lfu.access(B));
    }

    #[test]
    fn sieve_keeps_visited_entries_in_place() {
        // Figure 6.9: A, B, C cached (C oldest), A and C visited, then D evicts B.
        let mut sieve = Sieve::new(3);
        for key in [C, B, A] {
            sieve.access(key);
        }
        assert!(sieve.access(A));
        assert!(sieve.access(C));
        assert!(!sieve.access(D));
        assert_eq!(sieve.keys(), vec![D, A, C]);
    }

    #[test]
    fn fifo_ignores_hits_but_reinsertion_does_not() {
        let mut fifo = Fifo::new(2);
        let mut clock = FifoReinsertion::new(2);
        for policy in [&mut fifo as &mut dyn Policy, &mut clock] {
            policy.access(A);
            policy.access(B);
            policy.access(A); // hit
            policy.access(C); // FIFO evicts A; reinsertion keeps A and evicts B
        }
        assert!(!fifo.access(A));
        assert!(clock.access(A));
    }
}
