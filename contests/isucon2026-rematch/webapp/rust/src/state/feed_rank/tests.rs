use super::*;

fn fixture(count: usize) -> (OwnerState, ViewerContext) {
    let (state, mut viewer, _) = super::super::feed_selection_tests::fixture(count);
    viewer.friends_of_friends = viewer.friends.drain().collect();
    viewer
        .friends
        .extend(["engager0".into(), "engager1".into()]);
    let mut inner = state.inner.write().unwrap();
    for id in ["engager0", "engager1"] {
        inner.users.insert(
            id.into(),
            Arc::new(User {
                id: id.into(),
                status: "active".into(),
                ..Default::default()
            }),
        );
    }
    viewer.mutual_friends.insert("engager0".into(), 2);
    viewer.mutual_friends.insert("engager1".into(), 10);
    for n in 0..count {
        let author = format!("author-{n:08}");
        viewer.mutual_friends.insert(author.clone(), (n % 4) as i64);
        add_edge(&mut inner.friends, &author, "engager0");
        if n % 5 == 0 {
            add_edge(&mut inner.friends, &author, "engager1");
        }
        if n % 7 == 0 {
            inner.engagers.insert(
                format!("p{n:08}"),
                HashSet::from(["engager0".into(), "engager1".into()]),
            );
        }Arc::make_mut(
        inner.users.get_mut(&author).unwrap()).bio = "プロフィール".repeat(12);
    }
    drop(inner);
    (state, viewer)
}

// Previous handler: clone every eligible candidate, score all, stable-sort the
// time/id order by score, apply cursor, then retain at most 51.
fn reference(
    state: &OwnerState,
    viewer: &ViewerContext,
    before: Option<(i64, DateTime<Utc>, &str)>,
) -> Vec<(PostWithAuthor, i64)> {
    let mut posts = state
        .feed_posts(viewer, "friends-of-friends", None, "")
        .unwrap();
    let refs: Vec<_> = posts.iter().collect();
    let scores = state.recommendation_scores(viewer, &refs);
    posts.sort_by(|a, b| scores[&b.post.id].cmp(&scores[&a.post.id]));
    posts
        .into_iter()
        .filter(|p| {
            before.is_none_or(|(score, time, id)| {
                let actual = scores[&p.post.id];
                if actual != score {
                    actual < score
                } else if p.post.posted_at != time {
                    p.post.posted_at < time
                } else {
                    p.post.id.as_str() < id
                }
            })
        })
        .take(51)
        .map(|p| {
            let score = scores[&p.post.id];
            (p, score)
        })
        .collect()
}

fn assert_same(actual: &[(PostWithAuthor, i64)], expected: &[(PostWithAuthor, i64)]) {
    assert!(actual.len() <= 51);
    assert_eq!(actual.len(), expected.len());
    for ((a, a_score), (b, b_score)) in actual.iter().zip(expected) {
        assert_eq!(a_score, b_score);
        assert_eq!(
            serde_json::to_value(&a.post).unwrap(),
            serde_json::to_value(&b.post).unwrap()
        );
        assert_eq!(
            serde_json::to_value(&a.author).unwrap(),
            serde_json::to_value(&b.author).unwrap()
        );
    }
}

fn assert_all_pages(state: &OwnerState, viewer: &ViewerContext) {
    let mut before: Option<(i64, DateTime<Utc>, String)> = None;
    let mut seen = HashSet::new();
    loop {
        let cursor = before
            .as_ref()
            .map(|(score, time, id)| (*score, *time, id.as_str()));
        let expected = reference(state, viewer, cursor);
        let actual = state.ranked_feed_page(viewer, cursor);
        assert_same(&actual, &expected);
        for (post, _) in actual.iter().take(50) {
            assert!(seen.insert(post.post.id.clone()));
        }
        if actual.len() <= 50 {
            break;
        }
        let (post, score) = &actual[49];
        before = Some((*score, post.post.posted_at, post.post.id.clone()));
    }
}

#[tokio::test]
async fn borrowed_ranking_preserves_authorization_ties_cursor_and_changed_scores() {
    for count in [0, 1, 49, 50, 51, 52, 256] {
        let (state, mut viewer) = fixture(count);
        assert_all_pages(&state, &viewer);
        let at = DateTime::from_timestamp(1_793_923_200, 0).unwrap();
        for before in [
            (i64::MIN, at, "missing"),
            (i64::MAX, at, "missing"),
            (12, at, "p00000001"),
        ] {
            assert_same(
                &state.ranked_feed_page(&viewer, Some(before)),
                &reference(&state, &viewer, Some(before)),
            );
        }
        if count > 0 {
            let mut inner = state.inner.write().unwrap();
            let original = inner.posts["p00000000"].clone();
            // Multiple posts per author, including an older high-scoring post.
            let mut older = original;
            older.id = "older-high".into();
            older.posted_at -= chrono::TimeDelta::days(1);
            insert_post(&mut inner, older);
            inner.engagers.insert(
                "older-high".into(),
                HashSet::from(["engager0".into(), "engager1".into()]),
            );
            drop(inner);
            assert_all_pages(&state, &viewer);
            viewer.blocked.insert("author-00000000".into());
            assert_all_pages(&state, &viewer);
            viewer.blocked.clear();
            viewer.friends.insert("author-00000000".into());
            assert_all_pages(&state, &viewer);
            viewer.friends.remove("author-00000000");
            {
                let mut inner = state.inner.write().unwrap();Arc::make_mut(
                inner.users.get_mut("engager0").unwrap()).status = "deleted".into();Arc::make_mut(
                inner.users.get_mut("author-00000000").unwrap()).display_name =
                    "updated author".into();
                inner.posts.remove("p00000000");
                set_edge(&mut inner.friends, "author-00000000", "engager1", false);
            }
            assert_all_pages(&state, &viewer);
        }
        viewer.has_posted_today = false;
        assert!(state.ranked_feed_page(&viewer, None).is_empty());
        viewer.has_posted_today = true;
        state.inner.write().unwrap().windows.clear();
        assert!(state.ranked_feed_page(&viewer, None).is_empty());
    }
}

#[tokio::test]
#[ignore = "manual release comparison, candidate selection/scoring/page cloning without DB"]
async fn compare_rank_before_clone() {
    use std::hint::black_box;
    use std::time::Instant;
    for count in [16, 256, 1024] {
        let (state, viewer) = fixture(count);
        assert_same(
            &state.ranked_feed_page(&viewer, None),
            &reference(&state, &viewer, None),
        );
        for round in 0..4 {
            for current in if round % 2 == 0 {
                [false, true]
            } else {
                [true, false]
            } {
                let start = Instant::now();
                for _ in 0..200 {
                    black_box(if current {
                        state.ranked_feed_page(black_box(&viewer), None)
                    } else {
                        reference(black_box(&state), black_box(&viewer), None)
                    });
                }
                eprintln!(
                    "candidates={count} round={round} current={current} ns={}",
                    start.elapsed().as_nanos() / 200
                );
            }
        }
    }
}
