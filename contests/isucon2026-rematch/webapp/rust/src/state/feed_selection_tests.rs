use super::*;

use crate::post_model::PostLocation;
use sqlx::postgres::PgPoolOptions;

const WINDOWS: [(&str, &str); 3] = [
    ("asia", "019a6a36-0000-7000-8000-000000000001"),
    ("europe", "019a6a36-0000-7000-8000-000000000002"),
    ("america", "019a6a36-0000-7000-8000-000000000003"),
];

pub(super) fn fixture(count: usize) -> (OwnerState, ViewerContext, Vec<Post>) {
    let at = DateTime::from_timestamp(1_793_923_200, 0).unwrap();
    let mut inner = Inner::default();
    for (region, id) in WINDOWS {
        inner.windows.insert(
            region.to_owned(),
            PostingWindow {
                id: id.to_owned(),
                region: region.to_owned(),
                local_date: at.date_naive(),
                starts_at: at,
                on_time_deadline: at + chrono::Duration::hours(1),
                ended_at: None,
            },
        );
    }
    let mut friends = HashSet::new();
    let mut add =
        |id: String, author: String, status: &str, window: &str, visibility: &str, time| {
            let user = User {
                id: author.clone(),
                username: author.clone(),
                status: status.to_owned(),
                region: WINDOWS
                    .iter()
                    .find(|(_, id)| *id == window)
                    .map_or("asia", |(region, _)| *region)
                    .to_owned(),
                ..Default::default()
            };
            inner.users.insert(author.clone(), Arc::new(user));
            friends.insert(author.clone());
            let post = Post {
                image_id: format!("image-{id}"),
                id,
                author_id: author,
                posting_window_id: window.to_owned(),
                caption: "same response".to_owned(),
                visibility: visibility.to_owned(),
                post_location: PostLocation {
                    kind: "none".to_owned(),
                    ..Default::default()
                },
                posted_at: time,
                on_time_deadline: at + chrono::Duration::hours(1),
                window_ended_at: (window == "ended").then_some(at),
            };
            insert_post(&mut inner, post.clone());
            post
        };
    let mut expected = Vec::with_capacity(count);
    for n in 0..count {
        // Four posts share each timestamp; the larger ID must win the tie.
        expected.push(add(
            format!("p{n:08}"),
            format!("author-{n:08}"),
            "active",
            WINDOWS[n % WINDOWS.len()].1,
            "public",
            at + chrono::Duration::seconds((n / 4) as i64),
        ));
    }
    // These would lead the page if a limit were applied before authorization.
    for (author, status, window, visibility) in [
        ("viewer", "active", WINDOWS[0].1, "public"),
        ("blocked", "active", WINDOWS[1].1, "public"),
        ("inactive", "deleted", WINDOWS[2].1, "public"),
        ("expired", "active", "ended", "public"),
        ("private", "active", WINDOWS[0].1, "private"),
    ] {
        add(
            format!("z-{author}"),
            author.to_owned(),
            status,
            window,
            visibility,
            at + chrono::Duration::days(1),
        );
    }
    inner.follows.insert("viewer".to_owned(), friends.clone());
    let viewer = ViewerContext {
        user: inner.users["viewer"].clone(),
        has_posted_today: true,
        friends: friends.into(),
        friends_of_friends: FastSet::default(),
        mutual_friends: FastMap::default(),
        blocked: HashSet::from(["blocked".to_owned()]).into(),
    };
    expected.reverse();
    let db = PgPoolOptions::new()
        .connect_lazy("postgres://test-only@127.0.0.1:1/unused")
        .unwrap();
    (OwnerState::from_inner(db, inner), viewer, expected)
}

#[tokio::test]
async fn chronological_candidates_keep_authorization_ties_and_page_boundaries() {
    for count in [0, 1, 49, 50, 51, 52, 256] {
        let (state, mut viewer, expected) = fixture(count);
        for feed in ["friends", "public", "following"] {
            let mut start = 0;
            let mut cursor = None;
            loop {
                let (time, id) =
                    cursor.map_or((None, ""), |p: &Post| (Some(p.posted_at), p.id.as_str()));
                let actual = state.feed_posts(&viewer, feed, time, id).unwrap();
                let remaining = &expected[start..];
                let page = &remaining[..remaining.len().min(51)];
                assert_eq!(
                    actual.len(),
                    page.len(),
                    "{feed} count={count} start={start}"
                );
                assert_eq!(actual.len() > 50, remaining.len() > 50);
                for (actual, expected) in actual.iter().zip(page) {
                    assert_eq!(
                        serde_json::to_value(&actual.post).unwrap(),
                        serde_json::to_value(expected).unwrap()
                    );
                    assert_eq!(actual.author.id, expected.author_id);
                }
                if remaining.len() <= 50 {
                    break;
                }
                cursor = Some(&remaining[49]);
                start += 50;
            }
        }
        viewer.has_posted_today = false;
        for feed in ["friends", "public", "following"] {
            assert!(
                state
                    .feed_posts(&viewer, feed, None, "")
                    .unwrap()
                    .is_empty()
            );
        }
        viewer.has_posted_today = true;
        state.inner.write().unwrap().windows.clear();
        assert!(
            state
                .feed_posts(&viewer, "public", None, "")
                .unwrap()
                .is_empty()
        );
    }
}

#[tokio::test]
async fn feed_windows_change_independently_across_regions() {
    let (state, mut viewer, expected) = fixture(12);
    let mut ended = HashSet::new();
    for region in ["asia", "america", "europe"] {
        state.inner.write().unwrap().windows.remove(region);
        ended.insert(region);
        let remaining: Vec<_> = expected
            .iter()
            .filter(|post| {
                let (region, _) = WINDOWS
                    .iter()
                    .find(|(_, id)| *id == post.posting_window_id)
                    .unwrap();
                !ended.contains(region)
            })
            .map(|post| post.id.as_str())
            .collect();
        for feed in ["friends", "public", "following", "friends-of-friends"] {
            if feed == "friends-of-friends" {
                viewer.friends_of_friends = viewer.friends.iter().cloned().collect();
                viewer.friends.clear();
            }
            let actual = state.feed_posts(&viewer, feed, None, "").unwrap();
            assert_eq!(
                actual
                    .iter()
                    .map(|post| post.post.id.as_str())
                    .collect::<Vec<_>>(),
                remaining,
                "{feed} after ending {region}"
            );
            if feed == "friends-of-friends" {
                viewer.friends = viewer.friends_of_friends.drain().collect();
            }
        }
    }
}

#[tokio::test]
#[ignore = "manual release comparison; no DB"]
async fn chronological_candidates_benchmark() {
    use std::hint::black_box;
    use std::time::Instant;

    for count in [50, 512, 4096] {
        let (state, viewer, _) = fixture(count);
        for feed in ["friends", "public", "following"] {
            for round in 0..5 {
                let started = Instant::now();
                for _ in 0..100 {
                    black_box(
                        state
                            .feed_posts(black_box(&viewer), feed, None, "")
                            .unwrap(),
                    );
                }
                eprintln!(
                    "chronological feed={feed} posts={count} round={round} us={:.2}",
                    started.elapsed().as_secs_f64() * 1e6 / 100.0
                );
            }
        }
    }
}
