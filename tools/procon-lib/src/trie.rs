//! Trie Data Structure
//!
//! - Standard Trie
//! - XOR Trie for maximum XOR queries

/// Trie for strings
///
/// # Example
/// ```
/// use procon_lib::trie::Trie;
///
/// let mut trie = Trie::new();
/// trie.insert(b"apple");
/// trie.insert(b"app");
/// trie.insert(b"application");
///
/// assert!(trie.contains(b"app"));
/// assert!(trie.contains(b"apple"));
/// assert!(!trie.contains(b"ap"));
/// assert!(trie.starts_with(b"ap"));
/// assert_eq!(trie.count_prefix(b"app"), 3);
/// ```
#[derive(Default)]
pub struct Trie {
    children: [Option<Box<Trie>>; 26],
    endings: usize,
    count: usize,
}

impl Trie {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert one occurrence of a lowercase ASCII word.
    pub fn insert(&mut self, word: &[u8]) {
        let mut node = self;
        for &c in word {
            let idx = (c - b'a') as usize;
            node.count += 1;
            node = node.children[idx].get_or_insert_with(|| Box::new(Trie::default()));
        }
        node.count += 1;
        node.endings += 1;
    }

    /// Check if word exists
    pub fn contains(&self, word: &[u8]) -> bool {
        self.find(word).is_some_and(|node| node.endings > 0)
    }

    /// Check if any word starts with prefix
    pub fn starts_with(&self, prefix: &[u8]) -> bool {
        self.find(prefix).is_some()
    }

    /// Count words with given prefix
    pub fn count_prefix(&self, prefix: &[u8]) -> usize {
        self.find(prefix).map_or(0, |node| node.count)
    }

    fn find(&self, word: &[u8]) -> Option<&Trie> {
        let mut node = self;
        for &c in word {
            let idx = (c - b'a') as usize;
            node = node.children[idx].as_ref()?;
        }
        Some(node)
    }

    /// Delete one occurrence of a word, returning whether it existed.
    pub fn delete(&mut self, word: &[u8]) -> bool {
        fn delete_recursive(node: &mut Trie, word: &[u8], depth: usize) -> bool {
            if depth == word.len() {
                if node.endings == 0 {
                    return false;
                }
                node.endings -= 1;
                node.count -= 1;
                return true;
            }

            let idx = (word[depth] - b'a') as usize;
            if let Some(child) = &mut node.children[idx]
                && delete_recursive(child, word, depth + 1)
            {
                node.count -= 1;
                if child.count == 0 {
                    node.children[idx] = None;
                }
                return true;
            }
            false
        }

        delete_recursive(self, word, 0)
    }
}

/// XOR Trie for finding maximum XOR
///
/// # Example
/// ```
/// use procon_lib::trie::XorTrie;
///
/// let mut trie = XorTrie::new(30);  // up to 30 bits
/// trie.insert(5);   // 101
/// trie.insert(2);   // 010
/// trie.insert(3);   // 011
///
/// // Maximum XOR with 6 (110) is 6 ^ 5 = 3... wait
/// // 6 = 110, 5 = 101, XOR = 011 = 3
/// // 6 = 110, 2 = 010, XOR = 100 = 4
/// // 6 = 110, 3 = 011, XOR = 101 = 5
/// assert_eq!(trie.max_xor(6), 5);  // 6 ^ 3 = 5
/// ```
pub struct XorTrie {
    children: [Option<Box<XorTrie>>; 2],
    count: usize,
    max_bits: usize,
}

impl XorTrie {
    /// Create a new XOR trie with specified maximum bits
    pub fn new(max_bits: usize) -> Self {
        Self {
            children: [None, None],
            count: 0,
            max_bits: max_bits.min(u64::BITS as usize),
        }
    }

    /// Insert a number
    pub fn insert(&mut self, num: u64) {
        let max_bits = self.max_bits;
        let mut node = self;
        for i in (0..max_bits).rev() {
            let bit = ((num >> i) & 1) as usize;
            node.count += 1;
            node = node.children[bit].get_or_insert_with(|| Box::new(Self::new(0)));
        }
        node.count += 1;
    }

    /// Delete a number (returns true if it existed)
    pub fn delete(&mut self, num: u64) -> bool {
        fn delete_recursive(node: &mut XorTrie, num: u64, bit: usize) -> bool {
            if bit == 0 {
                if node.count == 0 {
                    return false;
                }
                node.count -= 1;
                return true;
            }

            let b = ((num >> (bit - 1)) & 1) as usize;
            if let Some(child) = &mut node.children[b]
                && delete_recursive(child, num, bit - 1)
            {
                node.count -= 1;
                if child.count == 0 {
                    node.children[b] = None;
                }
                return true;
            }
            false
        }

        delete_recursive(self, num, self.max_bits)
    }

    /// Find maximum XOR with given number
    ///
    /// Returns 0 if trie is empty
    pub fn max_xor(&self, num: u64) -> u64 {
        self.best_xor(num, 1).unwrap_or(0)
    }

    /// Find minimum XOR with given number, or `u64::MAX` if empty.
    pub fn min_xor(&self, num: u64) -> u64 {
        self.best_xor(num, 0).unwrap_or(u64::MAX)
    }

    fn best_xor(&self, num: u64, preferred_bit: usize) -> Option<u64> {
        if self.is_empty() {
            return None;
        }

        let mut node = self;
        let mut result = 0u64;

        for i in (0..self.max_bits).rev() {
            let bit = ((num >> i) & 1) as usize;

            let preferred = bit ^ preferred_bit;
            let chosen = if node.children[preferred].is_some() {
                preferred
            } else {
                1 - preferred
            };
            node = node.children[chosen].as_deref()?;
            if chosen != bit {
                result |= 1 << i;
            }
        }

        Some(result)
    }

    /// Check if trie is empty
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Get number of elements
    pub fn len(&self) -> usize {
        self.count
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_trie_basic() {
        let mut trie = Trie::new();
        trie.insert(b"apple");
        trie.insert(b"app");
        trie.insert(b"application");

        assert!(trie.contains(b"app"));
        assert!(trie.contains(b"apple"));
        assert!(!trie.contains(b"ap"));
        assert!(!trie.contains(b"apples"));
    }

    #[test]
    fn test_trie_prefix() {
        let mut trie = Trie::new();
        trie.insert(b"apple");
        trie.insert(b"app");
        trie.insert(b"application");

        assert!(trie.starts_with(b"ap"));
        assert!(trie.starts_with(b"app"));
        assert!(!trie.starts_with(b"b"));

        assert_eq!(trie.count_prefix(b"app"), 3);
        assert_eq!(trie.count_prefix(b"apple"), 1);
    }

    #[test]
    fn test_trie_delete() {
        let mut trie = Trie::new();
        trie.insert(b"app");
        trie.insert(b"apple");

        assert!(trie.contains(b"app"));
        assert!(trie.delete(b"app"));
        assert!(!trie.contains(b"app"));
        assert!(trie.contains(b"apple"));
    }

    #[test]
    fn deleting_one_occurrence_preserves_duplicates_and_longer_words() {
        let mut trie = Trie::new();
        trie.insert(b"app");
        trie.insert(b"app");
        trie.insert(b"apple");
        assert_eq!(trie.count_prefix(b"app"), 3);
        assert!(trie.delete(b"app"));
        assert!(trie.contains(b"app"));
        assert_eq!(trie.count_prefix(b"app"), 2);
        assert!(trie.delete(b"app"));
        assert!(!trie.delete(b"app"));
        assert_eq!(trie.count_prefix(b"app"), 1);
        assert!(trie.contains(b"apple"));
    }

    #[test]
    fn test_xor_trie() {
        let mut trie = XorTrie::new(30);
        trie.insert(5);
        trie.insert(2);
        trie.insert(3);

        assert_eq!(trie.max_xor(6), 5);
    }

    #[test]
    fn test_xor_trie_min() {
        let mut trie = XorTrie::new(30);
        trie.insert(5);
        trie.insert(2);
        trie.insert(3);

        assert_eq!(trie.min_xor(6), 6 ^ 5);
    }

    #[test]
    fn xor_queries_match_a_direct_scan_after_deletion() {
        let mut trie = XorTrie::new(64);
        assert_eq!(trie.min_xor(0), u64::MAX);
        assert_eq!(trie.max_xor(0), 0);
        let values = [0, 2, 3, 5, 1 << 63];
        for value in values {
            trie.insert(value);
        }
        assert!(trie.delete(3));
        for query in 0..16 {
            let scores = values.iter().filter(|&&v| v != 3).map(|v| query ^ v);
            assert_eq!(trie.min_xor(query), scores.clone().min().expect("values"));
            assert_eq!(trie.max_xor(query), scores.max().expect("values"));
        }
    }

    #[test]
    fn test_xor_trie_delete() {
        let mut trie = XorTrie::new(30);
        trie.insert(5);
        trie.insert(5);

        assert_eq!(trie.len(), 2);
        assert!(trie.delete(5));
        assert_eq!(trie.len(), 1);
        assert!(trie.delete(5));
        assert!(trie.is_empty());
    }
}
