//! DP Optimization Techniques
//!
//! - Convex Hull Trick (CHT)
//! - Li Chao Tree
//! - Monotone Queue

/// Convex Hull Trick for minimum query
///
/// Maintains a set of lines y = ax + b and answers minimum y queries.
///
/// # Example
/// ```
/// use procon_lib::dp_opt::ConvexHullTrickMin;
///
/// let mut cht = ConvexHullTrickMin::new();
/// cht.add_line(2, 1);   // y = 2x + 1
/// cht.add_line(1, 0);   // y = x
/// cht.add_line(-1, 5);  // y = -x + 5
///
/// assert_eq!(cht.query(0), 0);   // min at x=0: y=x gives 0
/// assert_eq!(cht.query(3), 2);   // min at x=3: y=-x+5 gives 2
/// ```
#[derive(Default)]
pub struct ConvexHullTrickMin {
    lines: Vec<(i64, i64)>, // (a, b) represents y = ax + b
}

impl ConvexHullTrickMin {
    pub fn new() -> Self {
        Self::default()
    }

    /// Check if line c is unnecessary given lines a and b
    fn bad(a: (i64, i64), b: (i64, i64), c: (i64, i64)) -> bool {
        // (b.b - a.b) / (a.a - b.a) >= (c.b - b.b) / (b.a - c.a)
        // Cross multiply to avoid floating point
        (b.1 - a.1) as i128 * (b.0 - c.0) as i128 >= (c.1 - b.1) as i128 * (a.0 - b.0) as i128
    }

    /// Add line y = ax + b
    ///
    /// Lines must be added in decreasing order of slope for correctness.
    pub fn add_line(&mut self, a: i64, b: i64) {
        let new_line = (a, b);
        while self.lines.len() >= 2 {
            let n = self.lines.len();
            if Self::bad(self.lines[n - 2], self.lines[n - 1], new_line) {
                self.lines.pop();
            } else {
                break;
            }
        }
        self.lines.push(new_line);
    }

    fn eval(line: (i64, i64), x: i64) -> i64 {
        line.0 * x + line.1
    }

    /// Query minimum y at x
    ///
    /// Binary search takes O(log N) for any query order.
    pub fn query(&self, x: i64) -> i64 {
        if self.lines.is_empty() {
            return i64::MAX;
        }

        // Binary search for optimal line
        let mut lo = 0;
        let mut hi = self.lines.len();

        while hi - lo > 1 {
            let mid = (lo + hi) / 2;
            if Self::eval(self.lines[mid - 1], x) > Self::eval(self.lines[mid], x) {
                lo = mid;
            } else {
                hi = mid;
            }
        }

        Self::eval(self.lines[lo], x)
    }

    /// Query with pointer (for monotonic queries)
    pub fn query_monotonic(&self, x: i64, ptr: &mut usize) -> i64 {
        if self.lines.is_empty() {
            return i64::MAX;
        }

        while *ptr + 1 < self.lines.len()
            && Self::eval(self.lines[*ptr], x) > Self::eval(self.lines[*ptr + 1], x)
        {
            *ptr += 1;
        }

        Self::eval(self.lines[*ptr], x)
    }
}

/// Li Chao Tree for minimum line query
///
/// Supports arbitrary order of line additions and queries.
///
/// # Example
/// ```
/// use procon_lib::dp_opt::LiChaoTree;
///
/// let mut tree = LiChaoTree::new(-1_000_000_000, 1_000_000_000);
/// tree.add_line(2, 1);   // y = 2x + 1
/// tree.add_line(-1, 5);  // y = -x + 5
/// tree.add_line(1, 0);   // y = x
///
/// assert_eq!(tree.query(0), 0);
/// assert_eq!(tree.query(3), 2);
/// ```
pub struct LiChaoTree {
    line: Option<(i64, i64)>,
    left: Option<Box<Self>>,
    right: Option<Box<Self>>,
    lo: i64,
    hi: i64,
}

impl LiChaoTree {
    /// Create a new Li Chao Tree for x in [lo, hi]
    pub fn new(lo: i64, hi: i64) -> Self {
        Self {
            line: None,
            left: None,
            right: None,
            lo,
            hi,
        }
    }

    fn eval(line: (i64, i64), x: i64) -> i64 {
        line.0 * x + line.1
    }

    fn midpoint(&self) -> i64 {
        // Round down even on negative intervals, so the left child always shrinks.
        ((i128::from(self.lo) + i128::from(self.hi)) >> 1) as i64
    }

    fn left(&mut self) -> &mut Self {
        let mid = self.midpoint();
        self.left
            .get_or_insert_with(|| Box::new(Self::new(self.lo, mid)))
    }

    fn right(&mut self) -> &mut Self {
        let mid = self.midpoint();
        self.right
            .get_or_insert_with(|| Box::new(Self::new(mid + 1, self.hi)))
    }

    /// Add line y = ax + b
    pub fn add_line(&mut self, a: i64, b: i64) {
        let mut line = (a, b);
        let mid = self.midpoint();
        let Some(current) = self.line.as_mut() else {
            self.line = Some(line);
            return;
        };

        if Self::eval(line, mid) < Self::eval(*current, mid) {
            std::mem::swap(current, &mut line);
        }
        if self.lo >= self.hi {
            return;
        }
        if Self::eval(line, self.lo) < Self::eval(*current, self.lo) {
            self.left().add_line(line.0, line.1);
        } else if Self::eval(line, self.hi) < Self::eval(*current, self.hi) {
            self.right().add_line(line.0, line.1);
        }
    }

    /// Query minimum y at x
    pub fn query(&self, x: i64) -> i64 {
        let result = self.line.map_or(i64::MAX, |line| Self::eval(line, x));
        let child = if x <= self.midpoint() {
            &self.left
        } else {
            &self.right
        };
        child
            .as_ref()
            .map_or(result, |node| result.min(node.query(x)))
    }

    /// Add segment line (only valid for x in [xl, xr])
    pub fn add_segment(&mut self, a: i64, b: i64, xl: i64, xr: i64) {
        if xl > xr || self.hi < xl || xr < self.lo {
            return;
        }
        if xl <= self.lo && self.hi <= xr {
            self.add_line(a, b);
            return;
        }
        let mid = self.midpoint();
        if xl <= mid {
            self.left().add_segment(a, b, xl, xr);
        }
        if xr > mid {
            self.right().add_segment(a, b, xl, xr);
        }
    }
}

/// Monotone Queue for sliding window minimum/maximum
///
/// # Example
/// ```
/// use procon_lib::dp_opt::MonotoneQueue;
///
/// let a = vec![1, 3, -1, -3, 5, 3, 6, 7];
/// let k = 3;
///
/// let mut mq = MonotoneQueue::new();
/// let mut result = Vec::new();
///
/// for i in 0..a.len() {
///     mq.push(a[i], i);
///     if i >= k - 1 {
///         mq.pop_old(i + 1 - k);
///         result.push(mq.get_min());
///     }
/// }
///
/// assert_eq!(result, vec![-1, -3, -3, -3, 3, 3]);
/// ```
#[derive(Default)]
pub struct MonotoneQueue {
    deque: std::collections::VecDeque<(i64, usize)>,
}

impl MonotoneQueue {
    pub fn new() -> Self {
        Self::default()
    }

    /// Push value with index
    pub fn push(&mut self, val: i64, idx: usize) {
        while self.deque.back().is_some_and(|&(v, _)| v >= val) {
            self.deque.pop_back();
        }
        self.deque.push_back((val, idx));
    }

    /// Remove elements with index < min_idx
    pub fn pop_old(&mut self, min_idx: usize) {
        while self.deque.front().is_some_and(|&(_, i)| i < min_idx) {
            self.deque.pop_front();
        }
    }

    /// Get minimum value in current window
    pub fn get_min(&self) -> i64 {
        self.deque.front().map_or(i64::MAX, |&(v, _)| v)
    }

    /// Check if queue is empty
    pub fn is_empty(&self) -> bool {
        self.deque.is_empty()
    }
}

/// Sliding window minimum for array
///
/// # Example
/// ```
/// use procon_lib::dp_opt::sliding_window_min;
///
/// let a = vec![1, 3, -1, -3, 5, 3, 6, 7];
/// let result = sliding_window_min(&a, 3);
/// assert_eq!(result, vec![-1, -3, -3, -3, 3, 3]);
/// ```
pub fn sliding_window_min(a: &[i64], k: usize) -> Vec<i64> {
    sliding_extreme(a, k, std::convert::identity)
}

/// Sliding window maximum for array
pub fn sliding_window_max(a: &[i64], k: usize) -> Vec<i64> {
    // Complement reverses the order and is its own inverse, even for i64::MIN.
    sliding_extreme(a, k, |x| !x)
}

fn sliding_extreme(a: &[i64], k: usize, transform: fn(i64) -> i64) -> Vec<i64> {
    if k == 0 || k > a.len() {
        return vec![];
    }

    let mut mq = MonotoneQueue::new();
    let mut result = Vec::with_capacity(a.len() - k + 1);

    for (i, &value) in a.iter().enumerate() {
        mq.push(transform(value), i);
        if i + 1 >= k {
            mq.pop_old(i + 1 - k);
            result.push(transform(mq.get_min()));
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_cht_min() {
        let mut cht = ConvexHullTrickMin::new();
        cht.add_line(2, 1);
        cht.add_line(1, 2);
        cht.add_line(0, 5);
        cht.add_line(-1, 10);

        assert_eq!(cht.query(0), 1);
        assert_eq!(cht.query(3), 5);
    }

    #[test]
    fn test_li_chao_tree() {
        let mut tree = LiChaoTree::new(-100, 100);
        tree.add_line(2, 1);
        tree.add_line(-1, 5);
        tree.add_line(1, 0);

        assert_eq!(tree.query(0), 0);
        assert_eq!(tree.query(3), 2);
        assert_eq!(tree.query(-5), -9); // y = 2x + 1
    }

    #[test]
    fn displaced_line_remains_available_away_from_the_midpoint() {
        let mut tree = LiChaoTree::new(-10, 10);
        tree.add_line(2, 1);
        tree.add_line(1, 0);
        assert_eq!(tree.query(-5), -9);
    }

    #[test]
    fn single_point_segment_works_on_a_wide_domain() {
        let mut tree = LiChaoTree::new(-1_000_000_000, 1_000_000_000);
        tree.add_segment(0, 7, 123, 123);
        assert_eq!(tree.query(123), 7);
        assert_eq!(tree.query(124), i64::MAX);
    }

    #[test]
    fn overlapping_segments_match_a_direct_scan() {
        let mut tree = LiChaoTree::new(-8, 7);
        let segments = [
            (3, 2, -10, 1),
            (-2, 4, -3, 5),
            (0, -5, -4, 0),
            (1, -8, 5, 5),
        ];
        for (i, &(a, b, l, r)) in segments.iter().enumerate() {
            tree.add_segment(a, b, l, r);
            for x in -8..=7 {
                let expected = segments[..=i]
                    .iter()
                    .filter(|&&(_, _, l, r)| (l..=r).contains(&x))
                    .map(|&(a, b, _, _)| a * x + b)
                    .min()
                    .unwrap_or(i64::MAX);
                assert_eq!(tree.query(x), expected, "segment {i}, x = {x}");
            }
        }
    }

    #[test]
    fn window_extremes_handle_zero_size_and_minimum_integer() {
        assert!(sliding_window_min(&[1], 0).is_empty());
        assert!(sliding_window_max(&[1], 0).is_empty());
        assert_eq!(sliding_window_max(&[i64::MIN, 1], 1), [i64::MIN, 1]);
    }

    #[test]
    fn test_monotone_queue() {
        let a = [1, 3, -1, -3, 5, 3, 6, 7];
        let k = 3;

        let mut mq = MonotoneQueue::new();
        let mut result = Vec::new();

        for (i, &value) in a.iter().enumerate() {
            mq.push(value, i);
            if i + 1 >= k {
                mq.pop_old(i + 1 - k);
                result.push(mq.get_min());
            }
        }

        assert_eq!(result, vec![-1, -3, -3, -3, 3, 3]);
    }

    #[test]
    fn test_sliding_window_min() {
        let a = vec![1, 3, -1, -3, 5, 3, 6, 7];
        assert_eq!(sliding_window_min(&a, 3), vec![-1, -3, -3, -3, 3, 3]);
    }

    #[test]
    fn test_sliding_window_max() {
        let a = vec![1, 3, -1, -3, 5, 3, 6, 7];
        assert_eq!(sliding_window_max(&a, 3), vec![3, 3, 5, 5, 6, 7]);
    }
}
