use super::super::*;
use crate::replica::{Batch, Cursor};

fn compare(state: &OwnerState, viewer: &ViewerContext) {
    let mut cursor = None;
    loop {
        let (at, id) = cursor
            .as_ref()
            .map_or((None, ""), |(at, id): &(DateTime<Utc>, String)| {
                (Some(*at), id.as_str())
            });
        let old = state
            .feed_posts_with_index(viewer, "public", at, id, false)
            .unwrap();
        let indexed = state
            .feed_posts_with_index(viewer, "public", at, id, true)
            .unwrap();
        assert_eq!(old, indexed, "cursor={cursor:?}");
        if old.len() < 51 {
            break;
        }
        let last = &old[49].post;
        cursor = Some((last.posted_at, last.id.clone()));
    }
}

#[tokio::test]
async fn index_matches_full_scan_across_pages_and_current_authorization() {
    for count in [0, 1, 49, 50, 51, 52, 256, 4096] {
        let (state, mut viewer, posts) = feed_selection_tests::fixture(count);
        compare(&state, &viewer);
        // An absent cursor between IDs at the same timestamp must also agree.
        for post in posts.iter().step_by(37) {
            let id = format!("{}-absent", post.id);
            assert_eq!(
                state.feed_posts_with_index(&viewer, "public", Some(post.posted_at), &id, false),
                state.feed_posts_with_index(&viewer, "public", Some(post.posted_at), &id, true),
            );
        }
        viewer
            .blocked
            .extend(posts.iter().step_by(2).map(|p| p.author_id.clone()));
        compare(&state, &viewer);
        {
            let mut inner = state.inner.write().unwrap();
            for post in posts.iter().step_by(3) {Arc::make_mut(
                inner.users.get_mut(&post.author_id).unwrap()).status = "deleted".to_owned();
            }
            inner.windows.remove("europe");
        }
        compare(&state, &viewer);
        viewer.has_posted_today = false;
        compare(&state, &viewer);
    }
}

#[tokio::test]
async fn index_tracks_replacement_visibility_time_and_removal() {
    let (state, viewer, posts) = feed_selection_tests::fixture(80);
    for original in posts.iter().step_by(7) {
        for visibility in [
            "private",
            "friends",
            "public",
            "friends_of_friends",
            "public",
        ] {
            let mut changed = original.clone();
            changed.visibility = visibility.to_owned();
            changed.posted_at += chrono::Duration::hours(5);
            changed.caption = format!("current {visibility}");
            // insert_post also removes a previous public ordering when replacing
            // an ID directly, rather than relying only on callers' remove_post.
            insert_post(&mut state.inner.write().unwrap(), changed);
            compare(&state, &viewer);
        }
        remove_post(&mut state.inner.write().unwrap(), &original.id);
        compare(&state, &viewer);
    }
    let inner = state.inner.read().unwrap();
    assert_eq!(
        inner.public_posts.0.len(),
        inner
            .posts
            .values()
            .filter(|p| p.visibility == "public")
            .count()
    );
}

fn snapshot(state: &OwnerState, epoch: &str) -> Batch {
    let value = serde_json::to_value(&*state.inner.read().unwrap()).unwrap();
    assert!(value.get("public_posts").is_none());
    Batch {
        cursor: Cursor {
            epoch: epoch.to_owned(),
            seq: 0,
        },
        from: 0,
        snapshot: Some(serde_json::from_value(value).unwrap()),
        changes: Vec::new(),
        filtered: false,
        as_of_micros: None,
        synchronous_writes: false,
        synchronous_user_auth: false,
        blob_gc_nonce: None,
    }
}

#[tokio::test]
async fn snapshot_rebuilds_index_and_changes_remove_old_entries() {
    let (source, viewer, posts) = feed_selection_tests::fixture(180);
    let replica = replication::replica_state_for_test();
    let mut cursor = replica
        .apply_replication(&Cursor::default(), snapshot(&source, "first"))
        .unwrap();
    compare(&replica, &viewer);
    assert_eq!(
        source.feed_posts_with_index(&viewer, "public", None, "", false),
        replica.feed_posts_with_index(&viewer, "public", None, "", true),
    );
    for original in posts.iter().take(3) {
        for visibility in [Some("private"), Some("public"), None] {
            let mut batch = snapshot(&source, "first");
            batch.snapshot = None;
            batch.from = cursor.seq;
            batch.cursor.seq = cursor.seq + 1;
            batch.changes = vec![(
                batch.cursor.seq,
                replication::Change::Post {
                    id: original.id.clone(),
                    post: visibility.map(|visibility| {
                        let mut p = original.clone();
                        p.visibility = visibility.to_owned();
                        p.posted_at += chrono::Duration::days(2);
                        p
                    }),
                    gone: visibility.is_none(),
                },
            )];
            cursor = replica.apply_replication(&cursor, batch).unwrap();
            compare(&replica, &viewer);
        }
    }
    let (fresh, fresh_viewer, _) = feed_selection_tests::fixture(3);
    replica
        .apply_replication(&cursor, snapshot(&fresh, "after-initialize"))
        .unwrap();
    compare(&replica, &fresh_viewer);
    assert_eq!(
        fresh.feed_posts_with_index(&fresh_viewer, "public", None, "", false),
        replica.feed_posts_with_index(&fresh_viewer, "public", None, "", true),
    );
}

#[tokio::test]
#[ignore = "manual release comparison; no DB"]
async fn public_index_comparison() {
    use std::hint::black_box;
    use std::time::Instant;

    for count in [16, 256, 1024, 4096] {
        let (state, mut viewer, posts) = feed_selection_tests::fixture(count);
        for block_stride in [0, 2, 1] {
            viewer.blocked.clear();
            if block_stride > 0 {
                viewer.blocked.extend(
                    posts
                        .iter()
                        .step_by(block_stride)
                        .map(|p| p.author_id.clone()),
                );
            }
            for round in 0..4 {
                for indexed in if round % 2 == 0 {
                    [false, true]
                } else {
                    [true, false]
                } {
                    let start = Instant::now();
                    for _ in 0..500 {
                        black_box(state.feed_posts_with_index(
                            black_box(&viewer),
                            "public",
                            None,
                            "",
                            indexed,
                        ));
                    }
                    eprintln!(
                        "public_index posts={count} block_stride={block_stride} round={round} indexed={indexed} us={:.2}",
                        start.elapsed().as_secs_f64() * 1e6 / 500.0
                    );
                }
            }
        }
        let mut index = super::Index::default();
        let start = Instant::now();
        for _ in 0..100 {
            for post in &posts {
                index.insert(post);
            }
            for post in &posts {
                index.remove(post);
            }
        }
        eprintln!(
            "public_index updates posts={count} insert_remove_us={:.3}",
            start.elapsed().as_secs_f64() * 1e6 / (100 * count) as f64
        );
    }
}
