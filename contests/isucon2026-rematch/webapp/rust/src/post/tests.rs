use super::*;

use sqlx::PgPool;
use sqlx::postgres::PgPoolOptions;

const FIXTURE: &str = r#"
INSERT INTO users (id, username, secret_key_hash, display_name, region, status)
SELECT id, id, repeat('00', 32), id, 'asia', status
FROM (VALUES
 ('viewer', 'active'), ('friend', 'active'), ('fof', 'active'), ('stranger', 'active'),
 ('blocked', 'active'), ('reverse-blocked', 'active'), ('deleted', 'deleted'),
 ('inactive-bridge', 'deleted'), ('fof-via-inactive', 'active')
) AS fixture(id, status);
INSERT INTO posting_windows (id, region, local_date, starts_at, on_time_deadline, ended_at)
VALUES
 ('active', 'asia', '2026-11-07', '2026-11-07 00:00:00Z', '2026-11-07 01:00:00Z', NULL),
 ('foreign-active', 'europe', '2026-11-08', '2026-11-07 00:00:00Z', '2026-11-07 01:00:00Z', NULL),
 ('ended', 'asia', '2026-11-06', '2026-11-06 00:00:00Z', '2026-11-06 01:00:00Z', '2026-11-07 00:00:00Z');
INSERT INTO friendships (id, user_low_id, user_high_id)
VALUES ('vf', 'friend', 'viewer'), ('ff', 'fof', 'friend'),
 ('vb', 'blocked', 'viewer'), ('vr', 'reverse-blocked', 'viewer'),
 ('vi', 'inactive-bridge', 'viewer'), ('fi', 'fof-via-inactive', 'inactive-bridge');
INSERT INTO block_relations (id, blocker_id, blocked_id)
VALUES ('b', 'viewer', 'blocked'), ('r', 'reverse-blocked', 'viewer');
INSERT INTO posts (id, author_id, posting_window_id, image_id, visibility, location_kind, posted_at)
SELECT u.id || '-' || visibility, u.id, 'active', u.id || '-image', visibility, 'none', '2026-11-07 00:30:00Z'
FROM users u CROSS JOIN (VALUES ('public'), ('friends'), ('friends_of_friends')) AS v(visibility);
INSERT INTO posts (id, author_id, posting_window_id, image_id, visibility, location_kind, posted_at, deleted_at)
VALUES
 ('self-ended', 'viewer', 'ended', 'self-ended-image', 'friends', 'none', '2026-11-06 00:30:00Z', NULL),
 ('friend-ended', 'friend', 'ended', 'friend-ended-image', 'public', 'none', '2026-11-06 00:30:00Z', NULL),
 ('deleted-post', 'friend', 'active', 'deleted-image', 'public', 'none', '2026-11-07 00:30:00Z', '2026-11-07 00:31:00Z'),
 ('private-post', 'stranger', 'active', 'private-image', 'private', 'none', '2026-11-07 00:30:00Z', NULL),
 ('cross-region', 'friend', 'foreign-active', 'foreign-image', 'public', 'none', '2026-11-07 00:30:00Z', NULL);
"#;

async fn fixture_pool() -> Result<PgPool, Error> {
    let url = std::env::var("POST_ACCESS_TEST_DATABASE_URL").map_err(anyhow::Error::from)?;
    let schema = format!("post_access_test_{}", uuid::Uuid::new_v4().simple());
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

// Preserve the original Rust policy as an independent oracle for the SQL path.
async fn reference_permissions(
    db: &mut PgConnection,
    viewer_id: &str,
    post_id: &str,
) -> Result<PostPermissions, Error> {
    let post = match get_post_with_author(&mut *db, post_id).await {
        Err(err) if err.is_no_rows() => return Ok(PostPermissions::default()),
        result => result?,
    };
    let viewer = match load_viewer_context(db, viewer_id).await {
        Err(err) if err.is_no_rows() => return Ok(PostPermissions::default()),
        result => result?,
    };
    let can_view = viewer.can_view(&post.post);
    let can_comment = if !can_view || post.post.window_ended_at.is_some() {
        false
    } else if viewer.user.id == post.post.author_id {
        viewer.has_posted_today
    } else if post.post.visibility == "public" {
        true
    } else {
        viewer.friends.contains(&post.post.author_id)
    };
    Ok(PostPermissions {
        can_view,
        can_comment,
    })
}

async fn post_ids(pool: &PgPool) -> Result<Vec<String>, Error> {
    let mut ids: Vec<String> = sqlx::query_scalar("SELECT id FROM posts ORDER BY id")
        .fetch_all(pool)
        .await?;
    ids.push("missing-post".to_owned());
    Ok(ids)
}

async fn compare(connection: &mut PgConnection, viewer: &str, post_id: &str) -> Result<(), Error> {
    let expected = reference_permissions(connection, viewer, post_id).await?;
    let actual = post_permissions(connection, viewer, post_id).await?;
    assert_eq!(actual, expected, "viewer={viewer} post={post_id}");
    assert_eq!(
        can_view_post(connection, viewer, post_id).await?,
        expected.can_view
    );
    assert_eq!(
        crate::comment::can_comment(connection, viewer, post_id).await?,
        expected.can_comment
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires POST_ACCESS_TEST_DATABASE_URL for an isolated PostgreSQL database"]
async fn permissions_match_original_policy() -> Result<(), Error> {
    let pool = fixture_pool().await?;
    let ids = post_ids(&pool).await?;
    let mut connection = pool.acquire().await?;
    let mut count = 0;
    for viewer in ["viewer", "deleted", "missing-user"] {
        for id in &ids {
            compare(&mut connection, viewer, id).await?;
            count += 1;
        }
    }
    eprintln!("permissions matrix: {count} comparisons");
    Ok(())
}

#[tokio::test]
#[ignore = "requires PostgreSQL 16 with pg_stat_statements in the isolated test database"]
async fn permissions_use_one_query_per_check() -> Result<(), Error> {
    let pool = fixture_pool().await?;
    let mut connection = pool.acquire().await?;
    let mut counts = Vec::new();
    for comment in [false, true] {
        sqlx::query("SELECT public.pg_stat_statements_reset()")
            .execute(&mut *connection)
            .await?;
        let allowed = if comment {
            crate::comment::can_comment(&mut connection, "viewer", "friend-public").await?
        } else {
            can_view_post(&mut connection, "viewer", "friend-public").await?
        };
        assert!(allowed);
        let count: i64 = sqlx::query_scalar(
            "SELECT COALESCE(sum(calls), 0)::bigint FROM public.pg_stat_statements WHERE dbid = (SELECT oid FROM pg_database WHERE datname = current_database()) AND query NOT LIKE '%pg_stat_statements%'",
        )
        .fetch_one(&mut *connection)
        .await?;
        counts.push(count);
    }
    eprintln!("view/comment SQL counts: {counts:?}");
    assert_eq!(counts, [1, 1]);
    Ok(())
}

#[tokio::test]
#[ignore = "requires POST_ACCESS_TEST_DATABASE_URL for an isolated PostgreSQL database"]
async fn permissions_reflect_committed_changes() -> Result<(), Error> {
    let pool = fixture_pool().await?;
    let ids = post_ids(&pool).await?;
    let mut connection = pool.acquire().await?;
    let mut count = 0;
    for mutation in [
        "INSERT INTO block_relations (id, blocker_id, blocked_id) VALUES ('friend-block', 'viewer', 'friend')",
        "DELETE FROM block_relations",
        "DELETE FROM friendships WHERE id = 'vf'",
        "UPDATE users SET region = 'europe' WHERE id = 'viewer'",
        "UPDATE posting_windows SET local_date = '2026-11-07' WHERE id = 'foreign-active'",
        "UPDATE posts SET deleted_at = clock_timestamp() WHERE author_id = 'viewer'",
        "UPDATE posts SET deleted_at = NULL WHERE author_id = 'viewer' AND posting_window_id = 'active'",
        "UPDATE users SET status = 'deleted' WHERE id = 'fof'",
        "UPDATE posting_windows SET ended_at = clock_timestamp() WHERE id = 'active'",
    ] {
        sqlx::query(mutation).execute(&mut *connection).await?;
        for id in &ids {
            compare(&mut connection, "viewer", id).await?;
            count += 1;
        }
    }
    eprintln!("committed changes: {count} comparisons");
    Ok(())
}

// ccarch-N6 段階(2c)：持ち主のメモリでの判定が、DB の post_permissions と全閲覧者×全投稿で一致すること（変更の後も）。
// メモリで判定できない投稿（終わった期間・削除・存在しない）は None で、呼び出し側が DB に戻る。
#[tokio::test]
#[ignore = "requires POST_ACCESS_TEST_DATABASE_URL for an isolated PostgreSQL database"]
async fn owner_memory_permissions_match_database() -> Result<(), Error> {
    let pool = fixture_pool().await?;
    // 画像の可否（段階2f）を SQL と比べるため、投稿の画像の行を作る（実データでは投稿の前に必ずある）
    sqlx::query("INSERT INTO image_objects (id, owner_user_id, data, media_type) SELECT DISTINCT ON (image_id) image_id, author_id, '\\x00', 'image/jpeg' FROM posts")
        .execute(&pool)
        .await?;
    let state = crate::state::OwnerState::load(pool.clone()).await?;
    let ids = post_ids(&pool).await?;
    let viewers: Vec<String> = sqlx::query_scalar("SELECT id FROM users ORDER BY id")
        .fetch_all(&pool)
        .await?;
    let mut checked = 0;
    for mutation in [
        "SELECT 1",
        "INSERT INTO block_relations (id, blocker_id, blocked_id) VALUES ('friend-block', 'viewer', 'friend')",
        "DELETE FROM block_relations",
        "DELETE FROM friendships WHERE id = 'vf'",
        "UPDATE users SET region = 'europe' WHERE id = 'viewer'",
        "UPDATE posting_windows SET local_date = '2026-11-07' WHERE id = 'foreign-active'",
        "UPDATE posts SET deleted_at = clock_timestamp() WHERE author_id = 'viewer'",
        "UPDATE posts SET deleted_at = NULL WHERE author_id = 'viewer' AND posting_window_id = 'active'",
        "UPDATE users SET status = 'deleted' WHERE id = 'fof'",
        "UPDATE posting_windows SET ended_at = clock_timestamp() WHERE id = 'active'",
    ] {
        sqlx::query(mutation).execute(&pool).await?;
        state.reload().await;
        assert!(state.user("stranger").is_some(), "reload succeeded");
        let mut connection = pool.acquire().await?;
        // 段階(2f)：投稿の画像の可否（メモリが答えるなら SQL も可視で同じ鍵）
        let images: Vec<(String, String)> = sqlx::query_as("SELECT image_id, author_id FROM posts")
            .fetch_all(&mut *connection)
            .await?;
        for (image_id, _) in &images {
            if let Some(hash) = state.visible_post_image(image_id) {
                let (sql_hash, visible): (String, bool) = sqlx::query_as(
                    r#"SELECT u.secret_key_hash, COALESCE(u.profile_image_id = i.id
                         OR EXISTS (SELECT 1 FROM posts p WHERE p.image_id = i.id AND p.author_id = u.id AND p.deleted_at IS NULL), false)
                       FROM image_objects i JOIN users u ON u.id = i.owner_user_id WHERE i.id = $1 AND u.status = 'active'"#,
                )
                .bind(image_id)
                .fetch_one(&mut *connection)
                .await?;
                assert!(visible, "after {mutation}: image {image_id}");
                assert_eq!(hash, sql_hash);
                checked += 1;
            }
        }
        for viewer in &viewers {
            // 段階(2e)：自分の今日の投稿
            if let Some(current) = state.my_current_post(viewer) {
                // テスト用データは1人に同じ日の投稿を複数持つ（実データは1日1件）ので、SQL の候補のどれかと一致すればよい
                let expected: Vec<String> = sqlx::query_scalar(
                    r#"SELECT p.id FROM posts p JOIN posting_windows w ON w.id = p.posting_window_id
                       JOIN users u ON u.id = p.author_id
                       JOIN posting_windows current ON current.region = u.region AND current.ended_at IS NULL
                                                  AND current.local_date = w.local_date
                       WHERE p.author_id = $1 AND p.deleted_at IS NULL"#,
                )
                .bind(viewer)
                .fetch_all(&mut *connection)
                .await?;
                match current {
                    None => assert!(expected.is_empty(), "after {mutation}: my current {viewer}"),
                    Some(post) => assert!(
                        expected.contains(&post.id),
                        "after {mutation}: my current {viewer}"
                    ),
                }
                checked += 1;
            }
        }
        for viewer in &viewers {
            for id in &ids {
                let expected = reference_permissions(&mut connection, viewer, id).await?;
                if let Some(actual) = state.post_permissions(viewer, id) {
                    assert_eq!(
                        actual, expected,
                        "after {mutation}: viewer={viewer} post={id}"
                    );
                    checked += 1;
                    // 詳細の応答に使う投稿も DB と同じ
                    let memory = state.active_post_with_author(id).unwrap();
                    let db = get_post_with_author(&mut *connection, id).await?;
                    assert_eq!(memory.post.caption, db.post.caption);
                    assert_eq!(memory.post.visibility, db.post.visibility);
                    assert_eq!(memory.author.id, db.author.id);
                }
            }
        }
    }
    eprintln!("memory permission comparisons: {checked}");
    assert!(checked > 100, "{checked}");
    Ok(())
}
