use super::*;

fn original(
    graph: &FastMap<String, SharedSet>,
    friends: &HashSet<String>,
    viewer: &str,
) -> (FastSet<String>, FastMap<String, i64>) {
    let mut reached = FastSet::default();
    let mut counts = FastMap::default();
    for friend in friends {
        for other in graph.get(friend).into_iter().flatten() {
            reached.insert(other.clone());
            if other != viewer {
                *counts.entry(other.clone()).or_default() += 1;
            }
        }
    }
    (reached, counts)
}

fn graph(
    friends_count: usize,
    degree: usize,
    shared: bool,
) -> (FastMap<String, SharedSet>, HashSet<String>) {
    let mut graph = FastMap::default();
    let mut friends = HashSet::new();
    for f in 0..friends_count {
        let id = uuid::Uuid::from_u128(1000 + f as u128).to_string();
        let mut neighbors = HashSet::from(["viewer".to_owned()]);
        for n in 0..degree {
            let value = if shared { n } else { f * degree + n };
            neighbors.insert(uuid::Uuid::from_u128(100_000 + value as u128).to_string());
        }
        graph.insert(id.clone(), neighbors.into());
        friends.insert(id);
    }
    (graph, friends)
}

#[test]
fn neighbor_sets_and_multiplicity_match_for_overlap_and_mutations() {
    for count in [0, 1, 4, 20, 64] {
        for degree in [0, 1, 4, 16] {
            for shared in [false, true] {
                let (mut graph, mut friends) = graph(count, degree, shared);
                assert_eq!(
                    collect(&graph, &friends, "viewer"),
                    original(&graph, &friends, "viewer")
                );
                if let Some(first) = friends.iter().next().cloned() {
                    graph.get_mut(&first).unwrap().remove("viewer");
                    graph.get_mut(&first).unwrap().insert(first.clone());
                    assert_eq!(
                        collect(&graph, &friends, "viewer"),
                        original(&graph, &friends, "viewer")
                    );
                    graph.remove(&first);
                    assert_eq!(
                        collect(&graph, &friends, "viewer"),
                        original(&graph, &friends, "viewer")
                    );
                    friends.remove(&first);
                    assert_eq!(
                        collect(&graph, &friends, "viewer"),
                        original(&graph, &friends, "viewer")
                    );
                }
            }
        }
    }
}

#[test]
#[ignore = "manual release comparison; second-degree graph collection only"]
fn compare_neighbor_key_clones() {
    use std::hint::black_box;
    use std::time::Instant;
    for (count, degree) in [(4, 4), (20, 16), (64, 32)] {
        for shared in [false, true] {
            let (graph, friends) = graph(count, degree, shared);
            assert_eq!(
                collect(&graph, &friends, "viewer"),
                original(&graph, &friends, "viewer")
            );
            for round in 0..4 {
                for current in if round % 2 == 0 {
                    [false, true]
                } else {
                    [true, false]
                } {
                    let start = Instant::now();
                    for _ in 0..500 {
                        black_box(if current {
                            collect(black_box(&graph), black_box(&friends), "viewer")
                        } else {
                            original(black_box(&graph), black_box(&friends), "viewer")
                        });
                    }
                    eprintln!(
                        "friends={count} degree={degree} shared={shared} round={round} current={current} ns={}",
                        start.elapsed().as_nanos() / 500
                    );
                }
            }
        }
    }
}
