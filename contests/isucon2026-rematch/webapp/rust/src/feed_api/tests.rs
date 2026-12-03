use super::*;

use sqlx::postgres::PgPoolOptions;

const FIXTURE: &str = r#"
INSERT INTO users (id, username, secret_key_hash, display_name, region, status)
SELECT id, id, repeat('00', 32), id, 'asia', status
FROM (VALUES
  ('viewer', 'active'), ('friend', 'active'), ('fof', 'active'),
  ('stranger', 'active'), ('blocked', 'active'), ('reverse-blocked', 'active'),
  ('deleted', 'deleted')
) AS fixture(id, status);

INSERT INTO posting_windows (id, region, local_date, starts_at, on_time_deadline, ended_at)
VALUES
  ('active', 'asia', '2026-11-07', '2026-11-07 00:00:00Z', '2026-11-07 01:00:00Z', NULL),
  ('foreign-active', 'europe', '2026-11-07', '2026-11-07 00:00:00Z', '2026-11-07 01:00:00Z', NULL),
  ('ended', 'asia', '2026-11-06', '2026-11-06 00:00:00Z', '2026-11-06 01:00:00Z', '2026-11-07 00:00:00Z');

INSERT INTO friendships (id, user_low_id, user_high_id)
VALUES ('viewer-friend', 'friend', 'viewer'), ('friend-fof', 'fof', 'friend'),
       ('viewer-blocked', 'blocked', 'viewer'),
       ('viewer-reverse-blocked', 'reverse-blocked', 'viewer');
INSERT INTO follows (id, follower_id, followee_id)
SELECT 'follow-' || id, 'viewer', id FROM users WHERE id <> 'viewer';
INSERT INTO block_relations (id, blocker_id, blocked_id)
VALUES ('block', 'viewer', 'blocked'), ('reverse-block', 'reverse-blocked', 'viewer');

INSERT INTO posts (id, author_id, posting_window_id, image_id, visibility, location_kind, posted_at)
SELECT author || '-post-' || lpad(n::text, 3, '0'), author, 'active',
       author || '-image-' || n,
       CASE n % 3 WHEN 0 THEN 'public' WHEN 1 THEN 'friends' ELSE 'friends_of_friends' END,
       'none', '2026-11-07 00:00:00Z'::timestamptz + ((position + n) / 2) * interval '1 second'
FROM (VALUES ('friend', 0), ('fof', 200), ('stranger', 400), ('blocked', 600),
             ('reverse-blocked', 800), ('deleted', 1000)) AS authors(author, position)
CROSS JOIN generate_series(1, 80) AS n;

INSERT INTO posts (id, author_id, posting_window_id, image_id, visibility, location_kind, posted_at, deleted_at)
VALUES
  ('self', 'viewer', 'active', 'self-image', 'public', 'none', '2026-11-07 01:00:00Z', NULL),
  ('cross-region', 'friend', 'foreign-active', 'cross-region-image', 'public', 'none', '2026-11-07 01:00:00Z', NULL),
  ('ended-post', 'friend', 'ended', 'ended-image', 'public', 'none', '2026-11-07 02:00:00Z', NULL),
  ('deleted-post', 'friend', 'active', 'deleted-image', 'public', 'none', '2026-11-07 03:00:00Z', '2026-11-07 03:00:01Z'),
  ('invalid-visibility', 'friend', 'active', 'invalid-image', 'private', 'none', '2026-11-07 04:00:00Z', NULL);
INSERT INTO comments (id, post_id, author_id, body, created_at)
VALUES ('rank-boost', 'fof-post-002', 'friend', 'rank boost', '2026-11-07 04:00:00Z');
"#;

async fn fixture_pool() -> Result<PgPool, Error> {
    let url = std::env::var("FEED_TEST_DATABASE_URL").map_err(anyhow::Error::from)?;
    let schema = format!("feed_sql_test_{}", uuid::Uuid::new_v4().simple());
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await?;
    admin.close().await;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |connection, _| {
            let statement = format!("SET search_path TO {schema}");
            Box::pin(async move {
                sqlx::query(&statement).execute(connection).await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../sql/001-schema.sql"),
        include_str!("../../../sql/003-image-directory.sql")
    ))
    .execute(&pool)
    .await?;
    sqlx::raw_sql(FIXTURE).execute(&pool).await?;
    Ok(pool)
}

async fn viewer_and_following(pool: &PgPool) -> Result<(ViewerContext, HashSet<String>), Error> {
    let viewer = load_viewer_context(&mut *pool.acquire().await?, "viewer").await?;
    let following = sqlx::query_scalar::<_, String>(
        "SELECT followee_id FROM follows WHERE follower_id = 'viewer'",
    )
    .fetch_all(pool)
    .await?
    .into_iter()
    .collect();
    Ok((viewer, following))
}

fn request(feed: &str, before: Option<&Post>) -> GetFeedRequest {
    GetFeedRequest {
        feed: feed.to_owned(),
        before_posted_at: before.map(|post| post.posted_at),
        before_id: before.map(|post| post.id.clone()).unwrap_or_default(),
        ..Default::default()
    }
}

// The original, unbounded selection is the policy oracle. Keep its filtering in
// Rust so it can detect an incorrect SQL predicate or LIMIT before authorization.
async fn reference_posts(
    pool: &PgPool,
    viewer: &ViewerContext,
    following: &HashSet<String>,
    input: &GetFeedRequest,
) -> Result<Vec<PostWithAuthor>, Error> {
    let ranked = input.feed == "friends-of-friends";
    let posts = select_posts_with_author(
        pool,
        r#"
  AND p.author_id <> $1 AND w.ended_at IS NULL
  AND ($2::timestamptz IS NULL OR (p.posted_at, p.id) < ($2, $3))
  ORDER BY p.posted_at DESC, p.id DESC
 "#,
        args![
            &viewer.user.id,
            if ranked { None } else { input.before_posted_at },
            if ranked { "" } else { input.before_id.as_str() }
        ],
    )
    .await?;
    Ok(posts
        .into_iter()
        .filter(|post| {
            viewer.can_view(&post.post) && matches_feed(viewer, following, &post.post, &input.feed)
        })
        .collect())
}

fn ids(posts: &[PostWithAuthor]) -> Vec<&str> {
    posts.iter().map(|post| post.post.id.as_str()).collect()
}

async fn assert_matches_reference(
    pool: &PgPool,
    viewer: &ViewerContext,
    following: &HashSet<String>,
    input: &GetFeedRequest,
) -> Result<(), Error> {
    let expected = reference_posts(pool, viewer, following, input).await?;
    let actual = select_feed_posts(pool, viewer, following, input).await?;
    assert!(
        actual.len() <= 51,
        "DB candidates must be bounded: {}",
        actual.len()
    );
    assert_eq!(ids(&actual), ids(&expected[..expected.len().min(51)]));
    assert_eq!(actual.len() > 50, expected.len() > 50);
    Ok(())
}

#[tokio::test]
#[ignore = "requires FEED_TEST_DATABASE_URL for an isolated PostgreSQL database"]
async fn visible_feeds_match_reference_with_cursors() -> Result<(), Error> {
    let pool = fixture_pool().await?;
    let (mut viewer, following) = viewer_and_following(&pool).await?;
    for feed in ["friends", "public", "following"] {
        let input = request(feed, None);
        let expected = reference_posts(&pool, &viewer, &following, &input).await?;
        assert!(expected.len() > 51, "fixture must exercise the limit");
        assert_matches_reference(&pool, &viewer, &following, &input).await?;
        for index in [0, 24, 49, expected.len() - 1] {
            let input = request(feed, Some(&expected[index].post));
            assert_matches_reference(&pool, &viewer, &following, &input).await?;
        }
    }
    for feed in ["friends", "public", "following"] {
        viewer.has_posted_today = false;
        assert_matches_reference(&pool, &viewer, &following, &request(feed, None)).await?;
    }
    viewer.has_posted_today = true;
    assert_matches_reference(&pool, &viewer, &HashSet::new(), &request("following", None)).await?;
    viewer.friends.clear();
    viewer.friends_of_friends.clear();
    for feed in ["friends", "public", "following"] {
        assert_matches_reference(&pool, &viewer, &following, &request(feed, None)).await?;
    }
    pool.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires FEED_TEST_DATABASE_URL for an isolated PostgreSQL database"]
async fn visible_candidates_respect_page_boundaries() -> Result<(), Error> {
    let pool = fixture_pool().await?;
    for count in [0_i32, 49, 50, 51, 75] {
        sqlx::query("DELETE FROM comments").execute(&pool).await?;
        sqlx::query("DELETE FROM posts WHERE author_id <> 'viewer'")
            .execute(&pool)
            .await?;
        sqlx::query(
            r#"
INSERT INTO posts (id, author_id, posting_window_id, image_id, visibility, location_kind, posted_at)
SELECT 'page-' || lpad(n::text, 3, '0'), 'friend', 'active', 'page-image-' || n,
       'public', 'none', '2026-11-07 00:00:00Z'::timestamptz
FROM generate_series(1, $1::int) AS n
"#,
        )
        .bind(count)
        .execute(&pool)
        .await?;
        let (viewer, following) = viewer_and_following(&pool).await?;
        for feed in ["friends", "public", "following"] {
            let input = request(feed, None);
            assert_matches_reference(&pool, &viewer, &following, &input).await?;
            let posts = select_feed_posts(&pool, &viewer, &following, &input).await?;
            assert_eq!(posts.len(), (count as usize).min(51));
        }
    }
    pool.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires FEED_TEST_DATABASE_URL for an isolated PostgreSQL database"]
async fn ranked_feed_retains_all_candidates_before_scoring() -> Result<(), Error> {
    let pool = fixture_pool().await?;
    let (viewer, following) = viewer_and_following(&pool).await?;
    let mut input = request("friends-of-friends", None);
    let posts = select_feed_posts(&pool, &viewer, &following, &input).await?;
    assert!(posts.len() > 51, "ranking must not truncate before scoring");
    let expected = reference_posts(&pool, &viewer, &following, &input).await?;
    let actual: Vec<_> = posts
        .iter()
        .filter(|post| {
            viewer.can_view(&post.post)
                && matches_feed(&viewer, &following, &post.post, &input.feed)
        })
        .collect();
    assert_eq!(actual.len(), expected.len());
    assert!(actual.len() > 51);
    let scores = recommendation_scores(&pool, &viewer, &actual).await?;
    let best = actual
        .iter()
        .max_by_key(|post| scores[&post.post.id])
        .unwrap();
    assert_eq!(best.post.id, "fof-post-002");
    assert!(
        actual
            .iter()
            .position(|post| post.post.id == "fof-post-002")
            .unwrap()
            >= 51
    );
    input.before_posted_at = Some(best.post.posted_at);
    input.before_id = best.post.id.clone();
    input.before_score = Some(scores[&best.post.id]);
    let with_cursor = select_feed_posts(&pool, &viewer, &following, &input).await?;
    assert_eq!(ids(&posts), ids(&with_cursor));
    pool.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires FEED_TEST_DATABASE_URL for an isolated PostgreSQL database"]
async fn owner_ranked_candidates_preserve_cursor_pages() -> Result<(), Error> {
    let pool = fixture_pool().await?;
    let state = crate::state::OwnerState::load(pool.clone()).await?;
    let (viewer, following) = viewer_and_following(&pool).await?;
    let expected = reference_posts(
        &pool,
        &viewer,
        &following,
        &request("friends-of-friends", None),
    )
    .await?;
    let refs: Vec<_> = expected.iter().collect();
    let scores = recommendation_scores(&pool, &viewer, &refs).await?;
    let mut ordered: Vec<_> = expected.iter().collect();
    ordered.sort_by(|a, b| scores[&b.post.id].cmp(&scores[&a.post.id]));
    assert_eq!(
        ordered[0].post.id, "fof-post-002",
        "oldest high score must survive"
    );
    assert!(ordered.len() > 51);

    // 最初のページ、同点の途中、末尾。時刻の条件を推薦の採点前に掛けない。
    for cursor in [None, Some(0), Some(24), Some(49), Some(ordered.len() - 1)] {
        let before = cursor.map(|i| &ordered[i].post);
        let mut input = request("friends-of-friends", before);
        input.before_score = before.map(|p| scores[&p.id]);
        let actual = state
            .feed_posts(
                &viewer,
                &input.feed,
                input.before_posted_at,
                &input.before_id,
            )
            .unwrap();
        assert_eq!(ids(&actual), ids(&expected));
        let refs: Vec<_> = actual.iter().collect();
        assert_eq!(state.recommendation_scores(&viewer, &refs), scores);
        let mut actual_ordered: Vec<_> = actual.iter().collect();
        actual_ordered.sort_by(|a, b| scores[&b.post.id].cmp(&scores[&a.post.id]));
        if let Some(before) = before {
            actual_ordered.retain(|p| {
                ranked_before(
                    scores[&p.post.id],
                    &p.post,
                    scores[&before.id],
                    before.posted_at,
                    &before.id,
                )
            });
        }
        let expected_page = &ordered[cursor.map_or(0, |i| i + 1)..];
        assert_eq!(actual_ordered.len() > 50, expected_page.len() > 50);
        assert_eq!(
            actual_ordered
                .iter()
                .take(50)
                .map(|p| p.post.id.as_str())
                .collect::<Vec<_>>(),
            expected_page
                .iter()
                .take(50)
                .map(|p| p.post.id.as_str())
                .collect::<Vec<_>>()
        );
    }
    pool.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "manual release comparison; requires FEED_TEST_DATABASE_URL"]
async fn owner_ranked_candidates_benchmark() -> Result<(), Error> {
    use std::hint::black_box;
    use std::time::Instant;

    let pool = fixture_pool().await?;
    sqlx::raw_sql(
        r#"
INSERT INTO users (id, username, secret_key_hash, display_name, region, status)
SELECT 'bench-' || n, 'bench-' || n, repeat('00', 32), 'bench-' || n, 'asia', 'active'
FROM generate_series(1, 5000) n;
INSERT INTO posts (id, author_id, posting_window_id, image_id, visibility, location_kind, posted_at)
SELECT 'bench-post-' || n, 'bench-' || n, 'active', 'bench-image-' || n, 'public', 'none',
       '2026-11-07 00:00:00Z'::timestamptz + (n / 2) * interval '1 second'
FROM generate_series(1, 5000) n;
"#,
    )
    .execute(&pool)
    .await?;
    let state = crate::state::OwnerState::load(pool.clone()).await?;
    let (mut viewer, following) = viewer_and_following(&pool).await?;
    for authors in [32, 256, 1024] {
        viewer
            .friends_of_friends
            .retain(|id| !id.starts_with("bench-"));
        viewer
            .friends_of_friends
            .extend((1..=authors).map(|n| format!("bench-{n}")));
        let expected = reference_posts(
            &pool,
            &viewer,
            &following,
            &request("friends-of-friends", None),
        )
        .await?;
        let candidates = state
            .feed_posts(&viewer, "friends-of-friends", None, "")
            .unwrap();
        let cloned = candidates.len();
        let filtered: Vec<_> = candidates
            .into_iter()
            .filter(|p| matches_feed(&viewer, &following, &p.post, "friends-of-friends"))
            .collect();
        assert_eq!(ids(&filtered), ids(&expected));
        for round in 0..5 {
            let started = Instant::now();
            for _ in 0..100 {
                let candidates = state
                    .feed_posts(black_box(&viewer), "friends-of-friends", None, "")
                    .unwrap();
                let visible: Vec<_> = candidates
                    .iter()
                    .filter(|p| {
                        viewer.can_view(&p.post)
                            && matches_feed(&viewer, &following, &p.post, "friends-of-friends")
                    })
                    .collect();
                black_box(state.recommendation_scores(&viewer, &visible));
                black_box(visible);
            }
            eprintln!(
                "fof authors={authors} round={round} cloned={cloned} kept={} us={:.2}",
                expected.len(),
                started.elapsed().as_secs_f64() * 1e6 / 100.0
            );
        }
    }
    pool.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires FEED_TEST_DATABASE_URL for an isolated PostgreSQL database"]
async fn feed_queries_observe_committed_relationship_and_post_changes() -> Result<(), Error> {
    let pool = fixture_pool().await?;
    for mutation in [
        "DELETE FROM block_relations",
        "DELETE FROM follows WHERE followee_id = 'friend'",
        "DELETE FROM friendships WHERE id = 'viewer-friend'",
        "UPDATE users SET status = 'deleted' WHERE id = 'stranger'",
        "UPDATE posts SET visibility = 'friends' WHERE author_id = 'fof'",
        "UPDATE posts SET deleted_at = clock_timestamp() WHERE id = 'self'",
    ] {
        sqlx::query(mutation).execute(&pool).await?;
        let (viewer, following) = viewer_and_following(&pool).await?;
        for feed in ["friends", "public", "following"] {
            assert_matches_reference(&pool, &viewer, &following, &request(feed, None)).await?;
        }
    }
    pool.close().await;
    Ok(())
}

async fn feed_response(pool: &PgPool, input: GetFeedRequest) -> Result<serde_json::Value, Error> {
    let context = Arc::new(HandlerContext {
        db: pool.clone(),
        config: crate::config::Config {
            region: "asia".to_owned(),
            db_host: String::new(),
            db_port: String::new(),
            db_user: String::new(),
            db_password: String::new(),
            db_name: String::new(),
            log_level: "error".to_owned(),
        },
        ip_bans: crate::ip_ban::IpBanList::default(),
        window_version: tokio::sync::watch::channel(0).1,
    });
    let session = Session {
        region: "asia".to_owned(),
        token: String::new(),
        user_id: "viewer".to_owned(),
        token_hash: String::new(),
        created_at: Utc::now(),
    };
    let response = get_feed_handler(State(context), Extension(session), Bind(input)).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .map_err(anyhow::Error::from)?;
    Ok(serde_json::from_slice(&body)?)
}

#[tokio::test]
#[ignore = "requires FEED_TEST_DATABASE_URL for an isolated PostgreSQL database"]
async fn handler_preserves_page_ids_has_more_and_ranked_scores() -> Result<(), Error> {
    let pool = fixture_pool().await?;
    let (viewer, following) = viewer_and_following(&pool).await?;
    for feed in ["friends", "public", "following", "friends-of-friends"] {
        let ranked = feed == "friends-of-friends";
        let mut input = request(feed, None);
        for _ in 0..2 {
            let expected = reference_posts(&pool, &viewer, &following, &input).await?;
            let mut candidates: Vec<_> = expected.iter().collect();
            let scores = if ranked {
                recommendation_scores(&pool, &viewer, &candidates).await?
            } else {
                HashMap::new()
            };
            if ranked {
                candidates.sort_by(|a, b| scores[&b.post.id].cmp(&scores[&a.post.id]));
                if let (Some(score), Some(posted_at)) = (input.before_score, input.before_posted_at)
                {
                    candidates.retain(|post| {
                        ranked_before(
                            scores[&post.post.id],
                            &post.post,
                            score,
                            posted_at,
                            &input.before_id,
                        )
                    });
                }
            }
            let has_more = candidates.len() > 50;
            candidates.truncate(50);
            let next = candidates.last().copied().unwrap();
            let mut next_input = request(feed, Some(&next.post));
            next_input.before_score = ranked.then(|| scores[&next.post.id]);
            let body = feed_response(&pool, input).await?;
            assert_eq!(body["hasMore"], has_more);
            let items = body["items"].as_array().unwrap();
            assert_eq!(items.len(), candidates.len());
            for (item, expected) in items.iter().zip(candidates) {
                assert_eq!(item["id"], expected.post.id);
                if ranked {
                    assert_eq!(item["score"], scores[&expected.post.id]);
                } else {
                    assert!(item.get("score").is_none());
                }
            }
            input = next_input;
        }
    }
    sqlx::query("UPDATE posts SET deleted_at = clock_timestamp() WHERE id = 'self'")
        .execute(&pool)
        .await?;
    for feed in ["friends", "public", "following"] {
        let body = feed_response(&pool, request(feed, None)).await?;
        assert_eq!(body["items"].as_array().unwrap().len(), 0);
        assert_eq!(body["hasMore"], false);
    }
    pool.close().await;
    Ok(())
}

// Run alone: installing the global owner is process-wide, as in the server.
#[tokio::test]
#[ignore = "requires isolated FEED_TEST_DATABASE_URL and ISUREAL_FEED_JSON_CACHE=1; run alone"]
async fn cached_handler_uses_current_owner_after_mutations_and_reload() -> Result<(), Error> {
    assert!(fragments::cache().is_some());
    let pool = fixture_pool().await?;
    let state = crate::state::enable(&pool).await?;
    let warm = feed_response(&pool, request("friends", None)).await?;
    assert_eq!(warm, feed_response(&pool, request("friends", None)).await?);
    assert!(warm["items"].as_array().unwrap().iter().any(|p| p["author"]["id"] == "friend"));
    sqlx::query("UPDATE users SET display_name='changed', bio='new bio', profile_image_id='new-profile', secret_key_hash=repeat('01',32) WHERE id='friend'").execute(&pool).await?;
    state.refresh_user("friend").await;
    let changed = feed_response(&pool, request("friends", None)).await?;
    for item in changed["items"].as_array().unwrap() {
        if item["author"]["id"] == "friend" {
            assert_eq!(item["author"]["displayName"], "changed");
            assert_eq!(item["author"]["bio"], "new bio");
            assert!(item["author"]["profileImageUrl"].as_str().unwrap().contains("new-profile"));
            let old = warm["items"].as_array().unwrap().iter().find(|old| old["id"] == item["id"]).unwrap();
            assert_ne!(old["imageUrl"], item["imageUrl"]);
        }
    }
    sqlx::query("INSERT INTO block_relations(id,blocker_id,blocked_id) VALUES ('new-block','friend','viewer')").execute(&pool).await?;
    state.refresh_relationship("viewer", "friend").await;
    let blocked = feed_response(&pool, request("friends", None)).await?;
    assert!(blocked["items"].as_array().unwrap().iter().all(|p| p["author"]["id"] != "friend"));
    sqlx::query("DELETE FROM block_relations WHERE id='new-block'").execute(&pool).await?;
    state.refresh_relationship("viewer", "friend").await;
    let id = changed["items"][0]["id"].as_str().unwrap();
    sqlx::query("UPDATE posts SET caption='new caption', visibility='private' WHERE id=$1").bind(id).execute(&pool).await?;
    state.refresh_post(id).await;
    let private = feed_response(&pool, request("friends", None)).await?;
    assert!(private["items"].as_array().unwrap().iter().all(|p| p["id"] != id));
    sqlx::query("UPDATE posts SET visibility='public' WHERE id=$1").bind(id).execute(&pool).await?;
    state.refresh_post(id).await;
    let visible = feed_response(&pool, request("friends", None)).await?;
    assert_eq!(visible["items"].as_array().unwrap().iter().find(|p| p["id"] == id).unwrap()["caption"], "new caption");
    sqlx::query("UPDATE posts SET deleted_at=clock_timestamp() WHERE id=$1").bind(id).execute(&pool).await?;
    state.refresh_post(id).await;
    let deleted = feed_response(&pool, request("friends", None)).await?;
    assert!(deleted["items"].as_array().unwrap().iter().all(|p| p["id"] != id));
    sqlx::query("UPDATE users SET status='deleted' WHERE id='friend'").execute(&pool).await?;
    state.refresh_user("friend").await;
    let inactive = feed_response(&pool, request("friends", None)).await?;
    assert!(inactive["items"].as_array().unwrap().iter().all(|p| p["author"]["id"] != "friend"));
    // Same IDs after reset: keep the fragment cache warm while replacing state.
    sqlx::raw_sql("TRUNCATE users, posting_windows, posts, friendships, follows, block_relations, comments CASCADE").execute(&pool).await?;
    sqlx::raw_sql(FIXTURE).execute(&pool).await?;
    state.reload().await;
    assert_eq!(feed_response(&pool, request("friends", None)).await?, warm);
    sqlx::query("UPDATE posts SET deleted_at=clock_timestamp() WHERE id='self'").execute(&pool).await?;
    state.refresh_post("self").await;
    state.refresh_day_counts("viewer").await;
    for feed in ["friends", "public", "following", "friends-of-friends"] {
        let empty = feed_response(&pool, request(feed, None)).await?;
        assert!(empty["items"].as_array().unwrap().is_empty());
    }
    pool.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires isolated FEED_TEST_DATABASE_URL and ISUREAL_FEED_RANK_BEFORE_CLONE=1; run alone"]
async fn ranked_owner_handler_matches_sql_pages_after_mutations() -> Result<(), Error> {
    assert!(*RANK_BEFORE_CLONE);
    let pool = fixture_pool().await?;
    let state = crate::state::enable(&pool).await?;
    for mutation in [
        "SELECT 1",
        "UPDATE users SET display_name='changed fof', profile_image_id='profile-new', secret_key_hash=repeat('01',32) WHERE id='fof'",
        "DELETE FROM comments",
        "INSERT INTO block_relations(id,blocker_id,blocked_id) VALUES ('fof-block','fof','viewer')",
        "DELETE FROM block_relations WHERE id='fof-block'",
        "UPDATE posts SET visibility='friends' WHERE id='fof-post-080'",
        "UPDATE posts SET deleted_at=clock_timestamp() WHERE id='fof-post-078'",
        "UPDATE users SET status='deleted' WHERE id='fof'",
    ] {
        sqlx::query(mutation).execute(&pool).await?;
        state.reload().await;
        let (viewer, following) = viewer_and_following(&pool).await?;
        let mut input = request("friends-of-friends", None);
        loop {
            let expected = reference_posts(&pool, &viewer, &following, &input).await?;
            let mut candidates: Vec<_> = expected.iter().collect();
            let scores = recommendation_scores(&pool, &viewer, &candidates).await?;
            candidates.sort_by(|a, b| scores[&b.post.id].cmp(&scores[&a.post.id]));
            if let (Some(score), Some(time)) = (input.before_score, input.before_posted_at) {
                candidates.retain(|p| ranked_before(scores[&p.post.id], &p.post, score, time, &input.before_id));
            }
            let has_more = candidates.len() > 50;
            candidates.truncate(50);
            let expected_body = GetFeedResponse {
                items: candidates.iter().map(|p| FeedItemResponse {
                    create_post_response: new_post_response(&p.post, &p.author),
                    score: Some(scores[&p.post.id]),
                }).collect(),
                has_more,
            };
            let actual = feed_response(&pool, input).await?;
            assert_eq!(actual, serde_json::to_value(expected_body)?, "after {mutation}");
            if !has_more { break; }
            let last = candidates.last().unwrap();
            input = request("friends-of-friends", Some(&last.post));
            input.before_score = Some(scores[&last.post.id]);
        }
    }
    pool.close().await;
    Ok(())
}

// ccarch-N6 段階(2b)：持ち主のメモリで作る文脈とフィードの候補が、DB の経路と一致すること（全閲覧者・カーソルの全ページ・変更の後）。
async fn assert_owner_matches_db(
    pool: &PgPool,
    state: &crate::state::OwnerState,
) -> Result<(), Error> {
    // 段階(2h)：コメント一覧・RealMoji 一覧（先頭ページと、先頭の1件をカーソルにしたページ）
    let post_ids: Vec<String> = sqlx::query_scalar("SELECT id FROM posts")
        .fetch_all(pool)
        .await?;
    let mut list_checks = 0;
    for post_id in &post_ids {
        if let Some(memory) = state.post_comments(post_id, None, "") {
            let db = crate::comment::select_comments_with_author(
                pool,
                "AND c.post_id=$1 ORDER BY c.created_at,c.id LIMIT 51",
                args![post_id],
            )
            .await?;
            let ids = |rows: &[crate::comment::CommentWithAuthor]| {
                rows.iter()
                    .map(|c| c.comment.id.clone())
                    .collect::<Vec<_>>()
            };
            assert_eq!(ids(&memory), ids(&db), "comments {post_id}");
            if let Some(first) = db.first() {
                let after = state
                    .post_comments(post_id, Some(first.comment.created_at), &first.comment.id)
                    .unwrap();
                assert_eq!(ids(&after), ids(&db[1..]), "comments after {post_id}");
            }
            list_checks += 1;
        }
        if let Some(memory) = state.post_realmojis(post_id, None, "") {
            let db = crate::realmoji::select_current_real_mojis(
                pool,
                "AND r.post_id=$1 ORDER BY r.created_at DESC,r.id DESC LIMIT 51",
                args![post_id],
            )
            .await?;
            let ids = |rows: &[crate::realmoji::RealMojiWithReactor]| {
                rows.iter()
                    .map(|r| r.real_moji.id.clone())
                    .collect::<Vec<_>>()
            };
            assert_eq!(ids(&memory), ids(&db), "realmojis {post_id}");
            if let Some(first) = db.first() {
                let before = state
                    .post_realmojis(
                        post_id,
                        Some(first.real_moji.created_at),
                        &first.real_moji.id,
                    )
                    .unwrap();
                assert_eq!(ids(&before), ids(&db[1..]), "realmojis before {post_id}");
            }
        }
    }
    assert!(list_checks > 0);
    let viewers: Vec<String> = sqlx::query_scalar("SELECT id FROM users ORDER BY id")
        .fetch_all(pool)
        .await?;
    for viewer_id in &viewers {
        let db_context = load_viewer_context(&mut *pool.acquire().await?, viewer_id).await;
        let Ok(db_context) = db_context else {
            assert!(
                state.viewer_context(viewer_id, true).is_none(),
                "{viewer_id}"
            );
            continue;
        };
        let memory = state
            .viewer_context(viewer_id, true)
            .expect("active viewer");
        assert_eq!(memory.user.id, db_context.user.id);
        assert_eq!(
            memory.has_posted_today, db_context.has_posted_today,
            "{viewer_id}"
        );
        assert_eq!(memory.friends, db_context.friends, "{viewer_id}");
        assert_eq!(
            memory.friends_of_friends, db_context.friends_of_friends,
            "{viewer_id}"
        );
        assert_eq!(
            memory.mutual_friends, db_context.mutual_friends,
            "{viewer_id}"
        );
        assert_eq!(memory.blocked, db_context.blocked, "{viewer_id}");
        // 友達の友達：候補（全件）と推薦スコア
        {
            let input = request("friends-of-friends", None);
            let expected = select_feed_posts(pool, &db_context, &HashSet::new(), &input).await?;
            let actual = state
                .feed_posts(&memory, "friends-of-friends", None, "")
                .unwrap();
            // 最終応答で捨てる作者は複製しない。SQL の全候補を既存の認可と
            // feed 条件で絞った結果を、作者別索引から得た候補と比較する。
            let expected_visible: Vec<&str> = expected
                .iter()
                .filter(|post| {
                    db_context.can_view(&post.post)
                        && matches_feed(
                            &db_context,
                            &HashSet::new(),
                            &post.post,
                            "friends-of-friends",
                        )
                })
                .map(|post| post.post.id.as_str())
                .collect();
            assert_eq!(ids(&actual), expected_visible, "{viewer_id} fof candidates");
            let filtered: Vec<&PostWithAuthor> = expected
                .iter()
                .filter(|post| {
                    db_context.can_view(&post.post)
                        && matches_feed(
                            &db_context,
                            &HashSet::new(),
                            &post.post,
                            "friends-of-friends",
                        )
                })
                .collect();
            let expected_scores = recommendation_scores(pool, &db_context, &filtered).await?;
            let actual_refs: Vec<_> = actual.iter().collect();
            let actual_scores = state.recommendation_scores(&memory, &actual_refs);
            assert_eq!(actual_scores, expected_scores, "{viewer_id} fof scores");
            for (actual, expected) in actual.iter().zip(&filtered) {
                assert_eq!(
                    serde_json::to_value(&actual.post)?,
                    serde_json::to_value(&expected.post)?
                );
                assert_eq!(actual.author.id, expected.author.id);
                assert_eq!(actual.author.image_key, expected.author.image_key);
            }
        }
        // following：メモリのフォロー集合が DB と同じで、同じ集合から作る候補もページごとに同じ
        let db_following: HashSet<String> = sqlx::query_scalar::<_, String>(
            "SELECT followee_id FROM follows WHERE follower_id = $1",
        )
        .bind(viewer_id)
        .fetch_all(pool)
        .await?
        .into_iter()
        .collect();
        assert_eq!(
            state.followees(viewer_id),
            db_following,
            "{viewer_id} followees"
        );
        for feed in ["friends", "public", "following"] {
            let following = if feed == "following" {
                db_following.clone()
            } else {
                HashSet::new()
            };
            let mut input = request(feed, None);
            loop {
                let expected = select_feed_posts(pool, &db_context, &following, &input).await?;
                let actual = state
                    .feed_posts(&memory, feed, input.before_posted_at, &input.before_id)
                    .unwrap();
                assert_eq!(
                    ids(&actual),
                    ids(&expected),
                    "{viewer_id} {feed} {:?}",
                    input.before_id
                );
                for (a, e) in actual.iter().zip(&expected) {
                    assert_eq!(a.post.caption, e.post.caption);
                    assert_eq!(a.post.visibility, e.post.visibility);
                    assert_eq!(a.post.posted_at, e.post.posted_at);
                    assert_eq!(a.post.on_time_deadline, e.post.on_time_deadline);
                    assert_eq!(a.author.id, e.author.id);
                    assert_eq!(a.author.image_key, e.author.image_key);
                }
                if expected.len() < 51 {
                    break;
                }
                input = request(feed, Some(&expected[49].post));
            }
        }
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires FEED_TEST_DATABASE_URL for an isolated PostgreSQL database"]
async fn owner_memory_feed_matches_database_path() -> Result<(), Error> {
    let pool = fixture_pool().await?;
    let state = crate::state::OwnerState::load(pool.clone()).await?;
    assert_owner_matches_db(&pool, &state).await?;

    // 関係の変更（ブロック・友達の解除・承認）の後
    sqlx::query("INSERT INTO block_relations (id, blocker_id, blocked_id) VALUES ('b2', 'friend', 'viewer')")
        .execute(&pool)
        .await?;
    state.refresh_relationship("friend", "viewer").await;
    assert_owner_matches_db(&pool, &state).await?;
    sqlx::query("DELETE FROM block_relations WHERE id = 'b2'")
        .execute(&pool)
        .await?;
    state.refresh_relationship("friend", "viewer").await;
    sqlx::query("DELETE FROM friendships WHERE id = 'viewer-friend'")
        .execute(&pool)
        .await?;
    state.refresh_relationship("friend", "viewer").await;
    assert_owner_matches_db(&pool, &state).await?;
    sqlx::query("INSERT INTO friendships (id, user_low_id, user_high_id) VALUES ('vs', 'stranger', 'viewer')")
        .execute(&pool)
        .await?;
    state.refresh_relationship("stranger", "viewer").await;
    assert_owner_matches_db(&pool, &state).await?;

    // フォロー・解除と、ブロックが同じトランザクションで両向きのフォローを消した後
    sqlx::query("DELETE FROM follows WHERE follower_id = 'viewer' AND followee_id = 'fof'")
        .execute(&pool)
        .await?;
    state.refresh_relationship("viewer", "fof").await;
    assert_owner_matches_db(&pool, &state).await?;
    sqlx::query("INSERT INTO follows (id, follower_id, followee_id) VALUES ('fof-viewer', 'fof', 'viewer'), ('viewer-fof-again', 'viewer', 'fof')")
        .execute(&pool)
        .await?;
    state.refresh_relationship("fof", "viewer").await;
    assert_owner_matches_db(&pool, &state).await?;
    sqlx::query(
        "INSERT INTO block_relations (id, blocker_id, blocked_id) VALUES ('b3', 'viewer', 'fof')",
    )
    .execute(&pool)
    .await?;
    sqlx::query("DELETE FROM follows WHERE (follower_id = 'viewer' AND followee_id = 'fof') OR (follower_id = 'fof' AND followee_id = 'viewer')")
        .execute(&pool)
        .await?;
    state.refresh_relationship("viewer", "fof").await;
    assert_owner_matches_db(&pool, &state).await?;
    sqlx::query("DELETE FROM block_relations WHERE id = 'b3'")
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO follows (id, follower_id, followee_id) VALUES ('viewer-fof-third', 'viewer', 'fof')")
        .execute(&pool)
        .await?;
    state.refresh_relationship("viewer", "fof").await;
    assert_owner_matches_db(&pool, &state).await?;

    // 投稿の更新・削除・作成の後
    sqlx::query("UPDATE posts SET visibility = 'public', caption = 'changed' WHERE id = 'stranger-post-001'")
        .execute(&pool)
        .await?;
    state.refresh_post("stranger-post-001").await;
    sqlx::query("UPDATE posts SET deleted_at = clock_timestamp() WHERE id = 'fof-post-002'")
        .execute(&pool)
        .await?;
    state.refresh_post("fof-post-002").await;
    sqlx::query("INSERT INTO posts (id, author_id, posting_window_id, image_id, visibility, location_kind, posted_at) VALUES ('new-post', 'stranger', 'active', 'new-image', 'friends', 'none', '2026-11-07 09:00:00Z')")
        .execute(&pool)
        .await?;
    state.refresh_post("new-post").await;
    state.refresh_day_counts("stranger").await;
    assert_owner_matches_db(&pool, &state).await?;

    // コメント・RealMoji（推薦の友達の反応）の作成と削除の後
    sqlx::query("INSERT INTO comments (id, post_id, author_id, body, created_at) VALUES ('c-new', 'fof-post-003', 'friend', 'x', now())")
        .execute(&pool)
        .await?;
    state.refresh_engagement("fof-post-003").await;
    sqlx::query("INSERT INTO realmojis (id, post_id, reactor_id, image_id, reaction_type, created_at) VALUES ('r-new', 'fof-post-004', 'friend', 'ri', 'smile', now())")
        .execute(&pool)
        .await?;
    state.refresh_engagement("fof-post-004").await;
    assert_owner_matches_db(&pool, &state).await?;
    sqlx::query("UPDATE comments SET deleted_at = now() WHERE id = 'rank-boost'")
        .execute(&pool)
        .await?;
    state.refresh_engagement_of("comments", "rank-boost").await;
    sqlx::query("UPDATE realmojis SET replaced_at = now() WHERE id = 'r-new'")
        .execute(&pool)
        .await?;
    state.refresh_engagement_of("realmojis", "r-new").await;
    assert_owner_matches_db(&pool, &state).await?;

    // 退会した投稿者の投稿は出ない
    sqlx::query("UPDATE users SET status = 'deleted' WHERE id = 'stranger'")
        .execute(&pool)
        .await?;
    state.refresh_user("stranger").await;
    assert_owner_matches_db(&pool, &state).await?;

    // 期間の終了（次の期間の開始）の後は、終わった期間の投稿が出ない
    sqlx::query("UPDATE posting_windows SET ended_at = clock_timestamp() WHERE id = 'active'")
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO posting_windows (id, region, local_date, starts_at, on_time_deadline) VALUES ('next', 'asia', '2026-11-08', clock_timestamp(), clock_timestamp())")
        .execute(&pool)
        .await?;
    state.refresh_windows().await;
    assert_owner_matches_db(&pool, &state).await?;
    pool.close().await;
    Ok(())
}

// ccarch-N14：期間の刈り込みの競合（E36・E39 の版）で投稿と反応した利用者がメモリから外れ、後で投稿だけが
// refresh_post で戻ると、推薦の「友達の反応」が欠けて点数が 10×k 低くなる（ベンチの「点数が 10 です（20 以上…）」）。
// 投稿が戻るときに反応した利用者も読み直すこと、反応の読み直しで外れた投稿も戻ることを確かめる。
#[tokio::test]
#[ignore = "requires FEED_TEST_DATABASE_URL for an isolated PostgreSQL database"]
async fn pruned_post_heals_engagers_and_scores() -> Result<(), Error> {
    let pool = fixture_pool().await?;
    // 友達の友達の投稿に、閲覧者の友達2人が反応している状態にする
    sqlx::raw_sql(
        r#"INSERT INTO users (id, username, secret_key_hash, display_name, region) VALUES ('friend2', 'friend2', repeat('00', 32), 'friend2', 'asia');
           INSERT INTO friendships (id, user_low_id, user_high_id) VALUES ('vf2', 'friend2', 'viewer');
           INSERT INTO realmojis (id, post_id, reactor_id, image_id, reaction_type, created_at) VALUES ('rx', 'fof-post-003', 'friend', 'rxi', 'smile', now());
           INSERT INTO comments (id, post_id, author_id, body, created_at) VALUES ('cx', 'fof-post-003', 'friend2', 'x', now());"#,
    )
    .execute(&pool)
    .await?;
    let state = crate::state::OwnerState::load(pool.clone()).await?;
    assert_owner_matches_db(&pool, &state).await?;
    let score = |state: &crate::state::OwnerState| {
        let viewer = state.viewer_context("viewer", true).unwrap();
        let candidates = state
            .feed_posts(&viewer, "friends-of-friends", None, "")
            .unwrap();
        let refs: Vec<&PostWithAuthor> = candidates.iter().collect();
        state
            .recommendation_scores(&viewer, &refs)
            .get("fof-post-003")
            .copied()
    };
    let before = score(&state).expect("fof-post-003 is a candidate");

    // 刈り込みの競合で外れた → キャプションの変更などで投稿だけが refresh_post で戻る
    state.forget_post_for_test("fof-post-003");
    state.refresh_post("fof-post-003").await;
    assert_eq!(
        score(&state),
        Some(before),
        "refresh_post restores engagers too"
    );
    assert_owner_matches_db(&pool, &state).await?;

    // 外れた後に反応が来る → 反応の読み直しで投稿も戻る
    state.forget_post_for_test("fof-post-003");
    sqlx::query("INSERT INTO comments (id, post_id, author_id, body, created_at) VALUES ('cy', 'fof-post-003', 'friend', 'y', now())")
        .execute(&pool)
        .await?;
    state.refresh_engagement("fof-post-003").await;
    assert!(state.has_post_for_test("fof-post-003"));
    assert_eq!(score(&state), Some(before), "same friends engaged");
    assert_owner_matches_db(&pool, &state).await?;
    pool.close().await;
    Ok(())
}
