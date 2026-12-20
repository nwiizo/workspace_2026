//! Tree Algorithms
//!
//! - LCA (Lowest Common Ancestor) with binary lifting
//! - HLD (Heavy-Light Decomposition)
//! - Rerooting DP

// Keep children in input order and record a parent-first traversal. Reversing
// the traversal gives a bottom-up pass without recursion on long paths.
fn orient_edges<T>(
    graph: &mut [Vec<T>],
    root: usize,
    neighbor: impl Fn(&T) -> usize,
) -> (Vec<usize>, Vec<usize>) {
    let n = graph.len();
    let mut parent = vec![n; n];
    parent[root] = root;
    let mut order = Vec::with_capacity(n);
    order.push(root);
    let mut cursor = 0;
    while let Some(&v) = order.get(cursor) {
        cursor += 1;
        graph[v].retain(|edge| {
            let u = neighbor(edge);
            if parent[u] != n {
                return false;
            }
            parent[u] = v;
            order.push(u);
            true
        });
    }
    (parent, order)
}

struct RootedTree {
    children: Vec<Vec<usize>>,
    parent: Vec<usize>,
    depth: Vec<usize>,
    order: Vec<usize>,
}

impl RootedTree {
    fn new(n: usize, edges: &[(usize, usize)], root: usize) -> Self {
        let mut children = vec![vec![]; n];
        for &(u, v) in edges {
            children[u].push(v);
            children[v].push(u);
        }
        let (parent, order) = orient_edges(&mut children, root, |&u| u);
        let mut depth = vec![0; n];
        for &v in order.iter().skip(1) {
            depth[v] = depth[parent[v]] + 1;
        }
        Self {
            children,
            parent,
            depth,
            order,
        }
    }
}

/// LCA with binary lifting
///
/// # Example
/// ```
/// use procon_lib::tree::Lca;
///
/// // Tree:     0
/// //          / \
/// //         1   2
/// //        / \
/// //       3   4
/// let edges = vec![(0, 1), (0, 2), (1, 3), (1, 4)];
/// let lca = Lca::new(5, &edges, 0);
///
/// assert_eq!(lca.lca(3, 4), 1);
/// assert_eq!(lca.lca(3, 2), 0);
/// assert_eq!(lca.dist(3, 4), 2);
/// ```
pub struct Lca {
    parent: Vec<Vec<usize>>,
    depth: Vec<usize>,
}

impl Lca {
    /// Create LCA structure
    ///
    /// # Arguments
    /// - `n`: Number of vertices
    /// - `edges`: Undirected edges
    /// - `root`: Root vertex
    ///
    /// # Complexity
    /// - Construction: O(N log N)
    /// - Query: O(log N)
    pub fn new(n: usize, edges: &[(usize, usize)], root: usize) -> Self {
        let RootedTree {
            parent: direct,
            depth,
            ..
        } = RootedTree::new(n, edges, root);
        let log = (usize::BITS - n.leading_zeros()) as usize;
        let mut parent = Vec::with_capacity(log);
        parent.push(direct);

        // Binary lifting
        for k in 1..log {
            let prev = &parent[k - 1];
            parent.push(
                prev.iter()
                    .map(|&p| prev.get(p).copied().unwrap_or(n))
                    .collect(),
            );
        }

        Self { parent, depth }
    }

    /// Get LCA of u and v
    pub fn lca(&self, mut u: usize, mut v: usize) -> usize {
        if self.depth[u] > self.depth[v] {
            std::mem::swap(&mut u, &mut v);
        }

        // Bring v to same depth as u
        v = self.lift(v, self.depth[v] - self.depth[u]);

        if u == v {
            return u;
        }

        // Binary search for LCA
        for ancestors in self.parent.iter().rev() {
            if ancestors[u] != ancestors[v] {
                u = ancestors[u];
                v = ancestors[v];
            }
        }

        self.parent[0][u]
    }

    /// Get distance between u and v
    pub fn dist(&self, u: usize, v: usize) -> usize {
        self.depth[u] + self.depth[v] - 2 * self.depth[self.lca(u, v)]
    }

    /// Get depth of vertex v
    pub fn depth(&self, v: usize) -> usize {
        self.depth[v]
    }

    /// Get k-th ancestor of v (0-indexed, 0 = v itself)
    pub fn kth_ancestor(&self, v: usize, k: usize) -> Option<usize> {
        (k <= self.depth[v]).then(|| self.lift(v, k))
    }

    fn lift(&self, mut v: usize, k: usize) -> usize {
        for (i, ancestors) in self.parent.iter().enumerate() {
            if (k >> i) & 1 == 1 {
                v = ancestors[v];
            }
        }
        v
    }

    /// Get vertex on path from u to v at distance d from u
    pub fn jump(&self, u: usize, v: usize, d: usize) -> Option<usize> {
        let l = self.lca(u, v);
        let dist_ul = self.depth[u] - self.depth[l];
        let dist_vl = self.depth[v] - self.depth[l];

        if d <= dist_ul {
            self.kth_ancestor(u, d)
        } else if d <= dist_ul + dist_vl {
            self.kth_ancestor(v, dist_ul + dist_vl - d)
        } else {
            None
        }
    }
}

/// Heavy-Light Decomposition
///
/// Decomposes a tree into chains for efficient path queries.
///
/// # Example
/// ```
/// use procon_lib::tree::Hld;
///
/// let edges = vec![(0, 1), (0, 2), (1, 3), (1, 4)];
/// let hld = Hld::new(5, &edges, 0);
///
/// // Get path decomposition for queries
/// let path = hld.path(3, 4, false);
/// assert!(!path.is_empty());
/// ```
pub struct Hld {
    parent: Vec<usize>,
    depth: Vec<usize>,
    head: Vec<usize>,
    pos: Vec<usize>,
    size: Vec<usize>,
}

impl Hld {
    /// Create HLD structure
    ///
    /// # Complexity
    /// - Construction: O(N)
    /// - Path query: O(log N) chains
    pub fn new(n: usize, edges: &[(usize, usize)], root: usize) -> Self {
        let RootedTree {
            children,
            parent,
            depth,
            order,
        } = RootedTree::new(n, edges, root);
        let mut size = vec![1; n];
        let mut heavy = vec![n; n];

        for v in order.into_iter().rev() {
            for &u in &children[v] {
                size[v] += size[u];
                if heavy[v] == n || size[u] > size[heavy[v]] {
                    heavy[v] = u;
                }
            }
        }

        // DFS to compute head and position
        let mut head = vec![0; n];
        let mut pos = vec![0; n];
        let mut stack = vec![(root, root)];
        let mut next = 0;
        while let Some((v, h)) = stack.pop() {
            head[v] = h;
            pos[v] = next;
            next += 1;

            // Stack order keeps the heavy chain contiguous, then visits light children in order.
            for &u in children[v].iter().rev() {
                if u != heavy[v] {
                    stack.push((u, u));
                }
            }
            if heavy[v] < n {
                stack.push((heavy[v], h));
            }
        }

        Self {
            parent,
            depth,
            head,
            pos,
            size,
        }
    }

    /// Get LCA of u and v
    pub fn lca(&self, mut u: usize, mut v: usize) -> usize {
        while self.head[u] != self.head[v] {
            if self.depth[self.head[u]] > self.depth[self.head[v]] {
                u = self.parent[self.head[u]];
            } else {
                v = self.parent[self.head[v]];
            }
        }
        if self.depth[u] < self.depth[v] { u } else { v }
    }

    /// Get path decomposition as ranges [l, r] in DFS order
    ///
    /// If `vertex` is true, includes LCA; if false, excludes LCA (for edge queries).
    pub fn path(&self, mut u: usize, mut v: usize, vertex: bool) -> Vec<(usize, usize)> {
        let mut result = Vec::new();

        while self.head[u] != self.head[v] {
            if self.depth[self.head[u]] > self.depth[self.head[v]] {
                result.push((self.pos[self.head[u]], self.pos[u]));
                u = self.parent[self.head[u]];
            } else {
                result.push((self.pos[self.head[v]], self.pos[v]));
                v = self.parent[self.head[v]];
            }
        }

        if self.depth[u] > self.depth[v] {
            std::mem::swap(&mut u, &mut v);
        }

        let l = if vertex { self.pos[u] } else { self.pos[u] + 1 };
        if l <= self.pos[v] {
            result.push((l, self.pos[v]));
        }

        result
    }

    /// Get position in DFS order
    pub fn pos(&self, v: usize) -> usize {
        self.pos[v]
    }

    /// Get subtree range [l, r) in DFS order
    pub fn subtree(&self, v: usize) -> (usize, usize) {
        (self.pos[v], self.pos[v] + self.size[v])
    }
}

/// Rerooting DP template
///
/// Compute DP values for all vertices as root.
///
/// # Type Parameters
/// - `V`: Vertex DP value type
/// - `E`: Edge contribution type
///
/// # Example
/// ```
/// use procon_lib::tree::rerooting;
///
/// // Compute the greatest distance from each vertex.
/// let edges = vec![(0, 1, 1i64), (0, 2, 2), (1, 3, 3)];
/// let n = 4;
///
/// let result = rerooting(
///     n,
///     &edges,
///     || 0i64,           // identity
///     i64::max,
///     |v, e| v + e,
/// );
///
/// assert_eq!(result, [4, 3, 6, 6]);
/// ```
pub fn rerooting<V, E, Identity, Merge, AddEdge>(
    n: usize,
    edges: &[(usize, usize, E)],
    identity: Identity,
    merge: Merge,
    add_edge: AddEdge,
) -> Vec<V>
where
    V: Clone,
    E: Clone,
    Identity: Fn() -> V,
    Merge: Fn(V, V) -> V,
    AddEdge: Fn(V, E) -> V,
{
    let mut graph: Vec<Vec<(usize, E)>> = vec![vec![]; n];
    for (u, v, e) in edges {
        graph[*u].push((*v, e.clone()));
        graph[*v].push((*u, e.clone()));
    }

    if n == 0 {
        return Vec::new();
    }
    let (_, order) = orient_edges(&mut graph, 0, |&(u, _)| u);
    let mut dp = vec![identity(); n];
    for &v in order.iter().rev() {
        for (u, e) in &graph[v] {
            dp[v] = merge(dp[v].clone(), add_edge(dp[*u].clone(), e.clone()));
        }
    }

    // Before visiting v, result[v] holds just its parent's contribution.
    let mut result = vec![identity(); n];
    for v in order {
        let children = &graph[v];
        let from_parent = result[v].clone();
        let m = children.len();

        // Compute prefix and suffix products
        let mut prefix = vec![identity(); m + 1];
        let mut suffix = vec![identity(); m + 1];

        for i in 0..m {
            let (u, e) = &children[i];
            prefix[i + 1] = merge(prefix[i].clone(), add_edge(dp[*u].clone(), e.clone()));
        }
        for i in (0..m).rev() {
            let (u, e) = &children[i];
            suffix[i] = merge(add_edge(dp[*u].clone(), e.clone()), suffix[i + 1].clone());
        }

        // Result for v
        result[v] = merge(from_parent.clone(), prefix[m].clone());

        // Give each child all contributions except its own.
        for i in 0..m {
            let (u, e) = &children[i];
            result[*u] = add_edge(
                merge(
                    from_parent.clone(),
                    merge(prefix[i].clone(), suffix[i + 1].clone()),
                ),
                e.clone(),
            );
        }
    }

    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_lca() {
        let edges = vec![(0, 1), (0, 2), (1, 3), (1, 4)];
        let lca = Lca::new(5, &edges, 0);

        assert_eq!(lca.lca(3, 4), 1);
        assert_eq!(lca.lca(3, 2), 0);
        assert_eq!(lca.lca(0, 0), 0);
        assert_eq!(lca.dist(3, 4), 2);
        assert_eq!(lca.dist(3, 2), 3);
    }

    #[test]
    fn test_lca_kth_ancestor() {
        let edges = vec![(0, 1), (1, 2), (2, 3)];
        let lca = Lca::new(4, &edges, 0);

        assert_eq!(lca.kth_ancestor(3, 0), Some(3));
        assert_eq!(lca.kth_ancestor(3, 1), Some(2));
        assert_eq!(lca.kth_ancestor(3, 2), Some(1));
        assert_eq!(lca.kth_ancestor(3, 3), Some(0));
        assert_eq!(lca.kth_ancestor(3, 4), None);
    }

    #[test]
    fn test_hld() {
        let edges = vec![(0, 1), (0, 2), (1, 3), (1, 4)];
        let hld = Hld::new(5, &edges, 0);

        assert_eq!(hld.lca(3, 4), 1);
        assert_eq!(hld.lca(3, 2), 0);

        let path = hld.path(3, 4, true);
        assert!(!path.is_empty());
    }

    #[test]
    fn test_hld_subtree() {
        let edges = vec![(0, 1), (0, 2), (1, 3), (1, 4)];
        let hld = Hld::new(5, &edges, 0);

        let (l, r) = hld.subtree(0);
        assert_eq!(r - l, 5); // entire tree

        let (l1, r1) = hld.subtree(1);
        assert_eq!(r1 - l1, 3); // subtree of 1 has 3 nodes
    }

    #[test]
    fn long_chain_uses_one_heavy_path() {
        let n = 100_000;
        let edges: Vec<_> = (1..n).map(|v| (v - 1, v)).collect();
        let hld = Hld::new(n, &edges, n - 1);
        assert_eq!(hld.path(0, n - 1, true), [(0, n - 1)]);
        assert_eq!(hld.subtree(0), (n - 1, n));
    }

    #[test]
    fn path_ranges_cover_the_vertices_between_endpoints() {
        let edges = [(0, 1), (0, 2), (1, 3), (1, 4), (2, 5), (5, 6)];
        for root in 0..7 {
            let lca = Lca::new(7, &edges, root);
            let hld = Hld::new(7, &edges, root);
            for u in 0..7 {
                for v in 0..7 {
                    assert_eq!(hld.lca(u, v), lca.lca(u, v));
                    let mut expected: Vec<_> = (0..=lca.dist(u, v))
                        .map(|d| hld.pos(lca.jump(u, v, d).expect("vertex on path")))
                        .collect();
                    let mut actual: Vec<_> = hld
                        .path(u, v, true)
                        .into_iter()
                        .flat_map(|(l, r)| l..=r)
                        .collect();
                    expected.sort_unstable();
                    actual.sort_unstable();
                    assert_eq!(actual, expected);
                }
            }
        }
    }
}
