use super::*;

/// One owned key per distinct second-degree user, rather than per traversed
/// edge. The viewer belongs to the set if reached, but never to mutual counts.
pub(super) fn collect(
    graph: &FastMap<String, SharedSet>,
    friends: &HashSet<String>,
    viewer: &str,
) -> (FastSet<String>, FastMap<String, i64>) {
    let mut counts = FastMap::<String, i64>::default();
    for friend in friends {
        for other in graph.get(friend).into_iter().flat_map(|ids| ids.iter()) {
            if let Some(count) = counts.get_mut(other) {
                *count += 1;
            } else {
                counts.insert(other.clone(), 1);
            }
        }
    }
    let reached = counts.keys().cloned().collect();
    counts.remove(viewer);
    (reached, counts)
}

#[cfg(test)]
mod tests;
