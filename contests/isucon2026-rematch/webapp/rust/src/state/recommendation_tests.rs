use super::*;

// Original edge-union calculation. It remains the oracle for an algebraic
// simplification, including edges between two candidate authors.
fn reference(
    state: &OwnerState,
    viewer: &ViewerContext,
    posts: &[&PostWithAuthor],
) -> HashMap<String, i64> {
    let inner = state.inner.read().unwrap();
    let authors: FastSet<&str> = posts.iter().map(|p| p.post.author_id.as_str()).collect();
    let mut edges: FastSet<(&str, &str)> = FastSet::default();
    for author in &authors {
        for other in inner.friends.get(*author).into_iter().flatten() {
            let pair = if *author < other.as_str() {
                (*author, other.as_str())
            } else {
                (other.as_str(), *author)
            };
            edges.insert(pair);
        }
    }
    let mutual = |id: &str| viewer.mutual_friends.get(id).copied().unwrap_or_default();
    let mut connections: FastMap<&str, i64> = FastMap::default();
    for (low, high) in &edges {
        *connections.entry(low).or_default() += mutual(high);
        *connections.entry(high).or_default() += mutual(low);
    }
    posts
        .iter()
        .map(|post| {
            let engagement = inner
                .engagers
                .get(&post.post.id)
                .into_iter()
                .flatten()
                .filter(|id| viewer.friends.contains(*id))
                .filter(|id| inner.users.get(*id).is_some_and(|u| u.status == "active"))
                .count() as i64;
            let author = post.post.author_id.as_str();
            (
                post.post.id.clone(),
                10 * engagement
                    + 3 * mutual(author)
                    + connections.get(author).copied().unwrap_or_default().min(30),
            )
        })
        .collect()
}

fn fixture(count: usize, degree: usize) -> (OwnerState, ViewerContext, Vec<PostWithAuthor>) {
    let mut inner = Inner::default();
    let ids: Vec<_> = (0..count).map(|n| format!("u{n:05}")).collect();
    for (n, id) in ids.iter().enumerate() {
        inner.users.insert(
            id.clone(),
            Arc::new(User {
                id: id.clone(),
                status: if n % 13 == 0 { "deleted" } else { "active" }.into(),
                ..Default::default()
            }),
        );
        for d in 1..=degree.min(count - 1) {
            add_edge(&mut inner.friends, id, &ids[(n + d) % count]);
        }
    }
    let friends: HashSet<String> = ids.iter().step_by(7).cloned().collect();
    let mut mutual_friends = FastMap::default();
    for friend in &friends {
        for other in inner.friends.get(friend).into_iter().flatten() {
            *mutual_friends.entry(other.clone()).or_default() += 1;
        }
    }
    let viewer = ViewerContext {
        user: inner.users[&ids[0]].clone(),
        has_posted_today: true,
        friends: friends.into(),
        friends_of_friends: FastSet::default(),
        mutual_friends,
        blocked: HashSet::new().into(),
    };
    let at = DateTime::from_timestamp(1_793_923_200, 0).unwrap();
    let posts: Vec<_> = (0..count * 2)
        .map(|n| {
            let id = format!("p{n:05}");
            let author = &ids[n % count];
            inner.engagers.insert(
                id.clone(),
                ids.iter().skip(n % 7).step_by(11).cloned().collect(),
            );
            PostWithAuthor {
                post: Post {
                    id,
                    author_id: author.clone(),
                    posting_window_id: "active".into(),
                    image_id: "unused".into(),
                    caption: String::new(),
                    visibility: "public".into(),
                    post_location: Default::default(),
                    posted_at: at,
                    on_time_deadline: at,
                    window_ended_at: None,
                },
                author: User::clone(&inner.users[author]),
            }
        })
        .collect();
    let db = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://test-only@127.0.0.1:1/unused")
        .unwrap();
    (OwnerState::from_inner(db, inner), viewer, posts)
}

#[tokio::test]
async fn connection_scores_match_edge_union_for_subsets_and_mutations() {
    for degree in [0, 1, 4, 15] {
        let (state, mut viewer, posts) = fixture(48, degree);
        for stride in [1, 2, 5, 47, 1000] {
            let candidates: Vec<_> = posts.iter().step_by(stride).collect();
            assert_eq!(
                state.recommendation_scores(&viewer, &candidates),
                reference(&state, &viewer, &candidates)
            );
        }
        assert!(state.recommendation_scores(&viewer, &[]).is_empty());
        // Same viewer snapshot, current graph/engagement after a mutation:
        // the optimization must not retain a prior request's score.
        let candidates: Vec<_> = posts.iter().collect();
        {
            let mut inner = state.inner.write().unwrap();
            set_edge(&mut inner.friends, "u00001", "u00002", false);
            set_edge(&mut inner.friends, "u00001", "u00031", true);Arc::make_mut(
            inner.users.get_mut("u00007").unwrap()).status = "deleted".into();
            inner.engagers.remove("p00000");
        }
        assert_eq!(
            state.recommendation_scores(&viewer, &candidates),
            reference(&state, &viewer, &candidates)
        );
        viewer.friends.clear();
        viewer.mutual_friends.clear();
        assert_eq!(
            state.recommendation_scores(&viewer, &candidates),
            reference(&state, &viewer, &candidates)
        );
    }
}

#[tokio::test]
#[ignore = "manual release comparison; synthetic graph, no DB"]
async fn compare_connection_score_cost() {
    use std::hint::black_box;
    use std::time::Instant;
    for (count, degree) in [(60, 4), (500, 12), (2000, 24)] {
        let (state, viewer, posts) = fixture(count, degree);
        let candidates: Vec<_> = posts.iter().step_by(3).collect();
        assert_eq!(
            state.recommendation_scores(&viewer, &candidates),
            reference(&state, &viewer, &candidates)
        );
        for round in 0..4 {
            for current in if round % 2 == 0 {
                [false, true]
            } else {
                [true, false]
            } {
                let started = Instant::now();
                for _ in 0..200 {
                    black_box(if current {
                        state.recommendation_scores(black_box(&viewer), black_box(&candidates))
                    } else {
                        reference(
                            black_box(&state),
                            black_box(&viewer),
                            black_box(&candidates),
                        )
                    });
                }
                eprintln!(
                    "authors={count} degree={degree} candidates={} round={round} current={current} ns={}",
                    candidates.len(),
                    started.elapsed().as_nanos() / 200
                );
            }
        }
    }
}
