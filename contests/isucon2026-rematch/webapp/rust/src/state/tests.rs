// ccarch-N6 段階(1)：メモリの状態が DB と一致すること（読み直しの順序・初期化）と、
// 実際のルーター経由で書き込み直後の読み取りに反映されること。
// STATE_TEST_DATABASE_URL（例 postgres://isureal:***@127.0.0.1:25432/isureal）を指定したときだけ動く。
use super::*;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

use crate::config::Config;

mod notification_stagger;
mod window_open;

#[tokio::test]
async fn session_log_releases_user_shard_before_sync_but_blocks_reload() {
    use crate::session_log::{Record, SessionLog};
    use std::time::Duration;

    let db = PgPoolOptions::new()
        .connect_lazy("postgres://test-only@127.0.0.1:1/unused")
        .unwrap();
    let mut inner = Inner::default();
    inner.users.insert(
        "alice".to_owned(),
        Arc::new(User {
            id: "alice".to_owned(),
            status: "active".to_owned(),
            region: "asia".to_owned(),
            ..User::default()
        }),
    );
    let state = OwnerState::from_inner(db, inner);
    let dir = std::env::temp_dir().join(format!("session-shard-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("sessions.log");
    let log = SessionLog::open(path.clone(), Duration::from_secs(1)).unwrap();

    // Poll to the sync wait without scheduling another request between the
    // append and its memory update. Each request is still awaiting durability.
    let mut first = Box::pin(state.login_with_log(&log, "alice", "first"));
    assert!(futures_util::poll!(first.as_mut()).is_pending());
    assert!(
        state.session("first").is_some(),
        "publish before waiting for sync"
    );
    let mut second = Box::pin(state.login_with_log(&log, "alice", "second"));
    assert!(futures_util::poll!(second.as_mut()).is_pending());
    assert!(state.session("first").is_none());
    assert!(
        state.session("second").is_some(),
        "next login must acquire the same shard"
    );
    let mut logout = Box::pin(state.logout_with_log(&log, "alice", "second"));
    assert!(futures_util::poll!(logout.as_mut()).is_pending());
    assert!(
        state.session("second").is_none(),
        "logout must acquire the same shard"
    );
    assert!(
        state.sessions_refresh.try_write().is_err(),
        "reload/truncate must wait for sync"
    );

    let (first, second, logout) = tokio::join!(first, second, logout);
    let first_time = first.unwrap().unwrap();
    let second_time = second.unwrap().unwrap();
    logout.unwrap();
    assert!(state.sessions_refresh.try_write().is_ok());
    // An acknowledged batch must survive reopen in precisely the published order.
    let restarted = SessionLog::open(path, Duration::ZERO).unwrap();
    let mut records = Vec::new();
    restarted.replay(|record| records.push(record)).unwrap();
    assert_eq!(
        records,
        vec![
            Record::Login {
                user_id: "alice".to_owned(),
                token_hash: "first".to_owned(),
                created_at: first_time,
            },
            Record::Login {
                user_id: "alice".to_owned(),
                token_hash: "second".to_owned(),
                created_at: second_time,
            },
            Record::Logout {
                user_id: "alice".to_owned(),
                token_hash: "second".to_owned(),
            },
        ]
    );
    let mut replayed = Inner::default();
    for record in records {
        replayed.apply_session_record(record);
    }
    assert!(replayed.sessions.is_empty());
    std::fs::remove_dir_all(dir).unwrap();
}

pub(super) fn enable_owner_like_production() {
    // SAFETY: the ignored differential scenario is run in its own test process.
    unsafe {
        std::env::set_var("ISUREAL_STATE_OWNER", "1");
        std::env::set_var(
            "ISUREAL_SERVERS",
            "0.0.0.0:0=asia,127.0.0.1:0=europe,127.0.0.1:0=america",
        );
    }
}

async fn schema_pool() -> Result<PgPool, Error> {
    let url = std::env::var("STATE_TEST_DATABASE_URL").map_err(anyhow::Error::from)?;
    let schema = format!("state_test_{}", uuid::Uuid::new_v4().simple());
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await?;
    admin.close().await;
    let pool = PgPoolOptions::new()
        .max_connections(8)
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
    sqlx::raw_sql(
        r#"
   INSERT INTO users (id, username, secret_key_hash, display_name, region, status)
   VALUES ('a', 'a', repeat('11', 32), 'A', 'asia', 'active'),
          ('b', 'b', repeat('22', 32), 'B', 'europe', 'active'),
          ('gone', 'gone', repeat('33', 32), 'G', 'asia', 'deleted');
   INSERT INTO login_sessions (id, user_id, token_hash) VALUES
     ('s1', 'a', 'tok-a'), ('s2', 'b', 'tok-b'), ('s3', 'gone', 'tok-gone');
   INSERT INTO login_sessions (id, user_id, token_hash, active) VALUES ('s4', 'a', 'tok-old', false);
   INSERT INTO posting_windows (id, region, local_date, starts_at, on_time_deadline)
   VALUES ('w-asia', 'asia', '2026-11-07', now(), now() + interval '10 seconds');
  "#,
    )
    .execute(&pool)
    .await?;
    Ok(pool)
}

// 参照：main の session.rs と同じ SQL
async fn reference_session(
    pool: &PgPool,
    token_hash: &str,
) -> Result<Option<(String, String)>, Error> {
    Ok(sqlx::query_as(
        r#"SELECT s.user_id, u.region FROM login_sessions s JOIN users u ON u.id = s.user_id
           WHERE s.token_hash = $1 AND s.active = true AND u.status = 'active'"#,
    )
    .bind(token_hash)
    .fetch_optional(pool)
    .await?)
}

async fn assert_sessions_match(pool: &PgPool, state: &OwnerState) -> Result<(), Error> {
    let tokens: Vec<String> = sqlx::query_scalar("SELECT token_hash FROM login_sessions")
        .fetch_all(pool)
        .await?;
    for token in tokens.iter().map(String::as_str).chain(["no-such-token"]) {
        let expected = reference_session(pool, token).await?;
        let actual = state
            .session(token)
            .map(|session| (session.user_id, session.region));
        assert_eq!(actual, expected, "{token}");
    }
    Ok(())
}

#[tokio::test]
#[ignore = "requires STATE_TEST_DATABASE_URL for an isolated PostgreSQL database"]
async fn delayed_login_callback_does_not_restore_a_logged_out_session() -> Result<(), Error> {
    let pool = schema_pool().await?;
    let state = OwnerState::load(pool.clone()).await?;
    let first_created_at: DateTime<Utc> =
        sqlx::query_scalar("SELECT created_at FROM login_sessions WHERE token_hash = 'tok-a'")
            .fetch_one(&pool)
            .await?;

    // Login A has committed but its callback is delayed. Login B replaces it.
    let mut tx = pool.begin().await?;
    sqlx::query("UPDATE login_sessions SET active = false WHERE user_id = 'a'")
        .execute(&mut *tx)
        .await?;
    let second_created_at: DateTime<Utc> = sqlx::query_scalar(
        "INSERT INTO login_sessions (id, user_id, token_hash, created_at) VALUES ('s5', 'a', 'tok-a2', $1) RETURNING created_at",
    )
    .bind(first_created_at + chrono::Duration::seconds(1))
    .fetch_one(&mut *tx)
    .await?;
    tx.commit().await?;
    state
        .record_login_session("a", "tok-a2", second_created_at)
        .await;
    assert_sessions_match(&pool, &state).await?;

    // Logout B and its callback complete before the delayed callback of A.
    sqlx::query("UPDATE login_sessions SET active = false WHERE token_hash = 'tok-a2'")
        .execute(&pool)
        .await?;
    state.refresh_sessions("a").await;
    assert_sessions_match(&pool, &state).await?;
    state
        .record_login_session("a", "tok-a", first_created_at)
        .await;

    assert!(
        state.session("tok-a").is_none(),
        "a delayed login callback must not revive a superseded session after logout"
    );
    assert_sessions_match(&pool, &state).await?;
    pool.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires STATE_TEST_DATABASE_URL for an isolated PostgreSQL database"]
async fn delayed_friendship_callback_does_not_restore_an_unfriended_edge() -> Result<(), Error> {
    let pool = schema_pool().await?;
    sqlx::raw_sql("INSERT INTO image_objects(id,owner_user_id,data,media_type) VALUES('i-a','a','x','image/jpeg'),('i-b','b','x','image/jpeg'); INSERT INTO posts(id,author_id,posting_window_id,image_id,visibility,location_kind,posted_at) VALUES('p-a','a','w-asia','i-a','public','none',now()),('p-b','b','w-asia','i-b','friends','none',now())")
        .execute(&pool).await?;
    let state = OwnerState::load(pool.clone()).await?;
    // The accept commits, then an unfriend commits and its callback finishes.
    // Only the accept's post-commit callback is delayed by the executor.
    sqlx::query("INSERT INTO friendships(id,user_low_id,user_high_id) VALUES('edge','a','b')")
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM friendships WHERE id='edge'")
        .execute(&pool)
        .await?;
    state.refresh_relationship("a", "b").await;
    state.record_friendship("a", "b").await;
    let expected = crate::post::post_permissions(&mut *pool.acquire().await?, "a", "p-b").await?;
    assert!(!expected.can_view);
    let actual = state
        .post_permissions("a", "p-b")
        .expect("active post must use the owner");
    assert_eq!(
        actual, expected,
        "a delayed accept callback must not grant access after unfriend"
    );
    pool.close().await;
    Ok(())
}

// V201: control callback order with existing locks, without sleeps or test hooks.
#[tokio::test]
#[ignore = "requires STATE_TEST_DATABASE_URL for an isolated PostgreSQL database"]
async fn delayed_created_post_must_not_restore_deleted_day_count() -> Result<(), Error> {
    let pool = schema_pool().await?;
    let state = OwnerState::load(pool.clone()).await?;
    sqlx::raw_sql(
        "INSERT INTO image_objects (id, owner_user_id, data, media_type) \
         VALUES ('v201-image', 'a', decode('00', 'hex'), 'image/jpeg'); \
         INSERT INTO posts (id, author_id, posting_window_id, image_id, visibility, location_kind, posted_at) \
         VALUES ('v201-post', 'a', 'w-asia', 'v201-image', 'public', 'none', clock_timestamp());",
    )
    .execute(&pool)
    .await?;
    let post = crate::post::get_post(&pool, "v201-post").await?;

    let counts_guard = state.counts_refresh.write().await;
    let mut created = Box::pin(state.record_created_post(&post));
    assert!(matches!(
        futures_util::poll!(created.as_mut()),
        std::task::Poll::Pending
    ));
    assert!(state.post_for_test("v201-post").is_some());

    sqlx::query("UPDATE posts SET deleted_at=clock_timestamp() WHERE id='v201-post'")
        .execute(&pool)
        .await?;
    state.refresh_post("v201-post").await;
    assert!(state.post_for_test("v201-post").is_none());
    assert!(state.inner.read().unwrap().gone_posts.contains("v201-post"));

    drop(counts_guard);
    state.refresh_day_counts("a").await;
    let date = state.active_window("asia").unwrap().local_date;
    assert_eq!(state.day_counts("a", date), Some((0, 1)));
    created.await;

    let user = state.user("a").unwrap();
    let actual_counts = state.day_counts("a", date);
    assert_eq!(
        state.has_posted_today(&user),
        Some(false),
        "DB has no live post; delayed creation left memory counts={actual_counts:?}"
    );
    assert_eq!(actual_counts, Some((0, 1)));
    pool.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires STATE_TEST_DATABASE_URL for an isolated PostgreSQL database"]
async fn delayed_created_post_preserves_counts_after_window_end() -> Result<(), Error> {
    let pool = schema_pool().await?;
    let state = OwnerState::load(pool.clone()).await?;
    let date = state.active_window("asia").unwrap().local_date;
    sqlx::raw_sql(
        "INSERT INTO image_objects (id, owner_user_id, data, media_type) \
         VALUES ('ended-image', 'a', decode('00', 'hex'), 'image/jpeg'); \
         INSERT INTO posts (id, author_id, posting_window_id, image_id, visibility, location_kind, posted_at) \
         VALUES ('ended-post', 'a', 'w-asia', 'ended-image', 'public', 'none', clock_timestamp());",
    )
    .execute(&pool)
    .await?;
    let post = crate::post::get_post(&pool, "ended-post").await?;
    let counts_guard = state.counts_refresh.write().await;
    let mut created = Box::pin(state.record_created_post(&post));
    assert!(matches!(
        futures_util::poll!(created.as_mut()),
        std::task::Poll::Pending
    ));
    assert!(state.post_for_test("ended-post").is_some());

    // Refresh also marks an existing historical post as gone from the active cache.
    sqlx::query("UPDATE posting_windows SET ended_at=clock_timestamp() WHERE id='w-asia'")
        .execute(&pool)
        .await?;
    state.refresh_post("ended-post").await;
    assert!(
        state
            .inner
            .read()
            .unwrap()
            .gone_posts
            .contains("ended-post")
    );
    drop(counts_guard);
    created.await;

    let expected: (i64, i64) = sqlx::query_as(
        "SELECT count(*) FILTER (WHERE p.deleted_at IS NULL), count(*) FILTER (WHERE p.deleted_at IS NOT NULL) FROM posts p JOIN posting_windows w ON w.id=p.posting_window_id WHERE p.author_id='a' AND w.local_date=$1",
    )
    .bind(date)
    .fetch_one(&pool)
    .await?;
    assert_eq!(expected, (1, 0));
    assert_eq!(
        state.day_counts("a", date),
        Some(expected),
        "ending a window must not discard the existing post's day count"
    );
    pool.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires STATE_TEST_DATABASE_URL for an isolated PostgreSQL database"]
async fn loaded_state_matches_database() -> Result<(), Error> {
    let pool = schema_pool().await?;
    let state = OwnerState::load(pool.clone()).await?;
    assert_sessions_match(&pool, &state).await?;
    assert!(state.user("a").is_some());
    assert!(
        state.user("gone").is_none(),
        "get_user returns active users only"
    );
    assert_eq!(state.user("a").unwrap().image_key, vec![0x11; 32]);
    assert_eq!(state.active_window("asia").unwrap().id, "w-asia");
    assert!(state.active_window("europe").is_none());
    Ok(())
}

#[tokio::test]
#[ignore = "requires STATE_TEST_DATABASE_URL for an isolated PostgreSQL database"]
async fn refresh_after_each_write_matches_database() -> Result<(), Error> {
    let pool = schema_pool().await?;
    let state = OwnerState::load(pool.clone()).await?;
    // ログアウト
    sqlx::query("UPDATE login_sessions SET active = false WHERE token_hash = 'tok-a'")
        .execute(&pool)
        .await?;
    state.refresh_sessions("a").await;
    assert_sessions_match(&pool, &state).await?;
    // ログイン（他のセッションを置き換え）
    sqlx::query("UPDATE login_sessions SET active = false WHERE user_id = 'b'")
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO login_sessions (id, user_id, token_hash) VALUES ('s5', 'b', 'tok-b2')",
    )
    .execute(&pool)
    .await?;
    state.refresh_sessions("b").await;
    assert_sessions_match(&pool, &state).await?;
    // 地域の移動
    sqlx::query("UPDATE users SET region = 'america' WHERE id = 'b'")
        .execute(&pool)
        .await?;
    state.refresh_user("b").await;
    assert_eq!(state.session("tok-b2").unwrap().region, "america");
    assert_sessions_match(&pool, &state).await?;
    // 登録
    sqlx::query("INSERT INTO users (id, username, secret_key_hash, display_name, region) VALUES ('c', 'c', repeat('44', 32), 'C', 'asia')")
        .execute(&pool)
        .await?;
    state.refresh_user("c").await;
    assert_eq!(state.user("c").unwrap().display_name, "C");
    // 退会（利用者とセッション）
    sqlx::query("UPDATE users SET status = 'deleted' WHERE id = 'b'")
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE login_sessions SET active = false WHERE user_id = 'b'")
        .execute(&pool)
        .await?;
    state.refresh_user("b").await;
    state.refresh_sessions("b").await;
    assert!(state.user("b").is_none());
    assert_sessions_match(&pool, &state).await?;
    // 投稿期間の開始は版を進め、有効な期間を入れ替える
    let mut version = state.subscribe_windows();
    version.mark_unchanged();
    sqlx::query("UPDATE posting_windows SET ended_at = now() WHERE region = 'asia'")
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO posting_windows (id, region, local_date, starts_at, on_time_deadline) VALUES ('w2', 'asia', '2026-11-08', now(), now())")
        .execute(&pool)
        .await?;
    state.refresh_windows().await;
    assert!(version.has_changed().unwrap());
    assert_eq!(state.active_window("asia").unwrap().id, "w2");
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires STATE_TEST_DATABASE_URL for an isolated PostgreSQL database"]
async fn concurrent_writes_and_refreshes_end_at_database_state() -> Result<(), Error> {
    let pool = schema_pool().await?;
    let state = Arc::new(OwnerState::load(pool.clone()).await?);
    // 書き込み→読み直しを並行に流し、読み直しの順序が入れ替わっても最後はコミット済みの値になる
    let mut tasks = Vec::new();
    for n in 0..40 {
        let pool = pool.clone();
        let state = state.clone();
        tasks.push(tokio::spawn(async move {
            sqlx::query("UPDATE users SET display_name = $1 WHERE id = 'a'")
                .bind(format!("name-{n}"))
                .execute(&pool)
                .await
                .unwrap();
            state.refresh_user("a").await;
        }));
    }
    for task in tasks {
        task.await.unwrap();
    }
    let committed: String = sqlx::query_scalar("SELECT display_name FROM users WHERE id = 'a'")
        .fetch_one(&pool)
        .await?;
    assert_eq!(state.user("a").unwrap().display_name, committed);
    Ok(())
}

#[tokio::test]
#[ignore = "requires STATE_TEST_DATABASE_URL for an isolated PostgreSQL database"]
async fn reload_replaces_everything_after_initialize() -> Result<(), Error> {
    let pool = schema_pool().await?;
    let state = OwnerState::load(pool.clone()).await?;
    sqlx::raw_sql("TRUNCATE login_sessions; DELETE FROM posting_windows; UPDATE users SET region = 'europe' WHERE id = 'a'")
        .execute(&pool)
        .await?;
    state.reload().await;
    assert!(state.session("tok-b").is_none());
    assert!(state.active_window("asia").is_none());
    assert_eq!(state.user("a").unwrap().region, "europe");
    Ok(())
}

// 実際のルーター（地域 asia）を、状態の持ち主を有効にして動かす。
// プロセス共通の持ち主を有効にするので、他の DB テストと同じ実行に混ぜない（単独で実行する）：
// STATE_E2E_DATABASE_URL=... cargo test --lib router_reflects -- --ignored
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires STATE_E2E_DATABASE_URL; run alone because it enables the process-wide owner"]
async fn router_reflects_writes_immediately_with_owner_enabled() -> Result<(), Error> {
    let url = std::env::var("STATE_E2E_DATABASE_URL").map_err(anyhow::Error::from)?;
    let name = format!("state_e2e_{}", uuid::Uuid::new_v4().simple());
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&admin)
        .await?;
    admin.close().await;
    let base = url.rsplit_once('/').unwrap().0.to_owned();
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&format!("{base}/{name}"))
        .await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../sql/001-schema.sql"),
        include_str!("../../../sql/003-image-directory.sql")
    ))
    .execute(&pool)
    .await?;
    enable_owner_like_production();

    // postgres://user:password@host:port/db の形だけを扱う
    let rest = url.trim_start_matches("postgres://");
    let (credentials, address) = rest.split_once('@').unwrap();
    let (user, password) = credentials.split_once(':').unwrap();
    let (host, port) = address.split('/').next().unwrap().split_once(':').unwrap();
    let config = Config {
        region: "asia".to_owned(),
        db_host: host.to_owned(),
        db_port: port.to_owned(),
        db_user: user.to_owned(),
        db_password: password.to_owned(),
        db_name: name.clone(),
        log_level: "error".to_owned(),
    };
    let app = crate::new_server(config).await;
    let call = |method: &str, path: &str, token: Option<&str>, body: Option<serde_json::Value>| {
        let mut request = Request::builder().method(method).uri(path);
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let body = match body {
            Some(body) => {
                request = request.header("content-type", "application/json");
                Body::from(body.to_string())
            }
            None => Body::empty(),
        };
        let request = request.body(body).unwrap();
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = http_body_util::BodyExt::collect(response.into_body())
                .await
                .unwrap()
                .to_bytes();
            let json = serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_default();
            (status, json)
        }
    };

    let (status, registered) = call(
        "POST",
        "/api/auth/register",
        None,
        Some(serde_json::json!({"username": "alice", "displayName": "Alice", "region": "asia"})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let secret = registered["secretKey"].as_str().unwrap().to_owned();
    let login = || {
        call(
            "POST",
            "/api/auth/login",
            None,
            Some(serde_json::json!({"username": "alice", "secretKey": secret})),
        )
    };
    let (status, first) = login().await;
    assert_eq!(status, StatusCode::OK);
    let first = first["token"].as_str().unwrap().to_owned();
    let (status, me) = call("GET", "/api/me", Some(&first), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(me["displayName"], "Alice");

    // 再ログインで前のトークンは置き換えられる
    let (_, second) = login().await;
    let second = second["token"].as_str().unwrap().to_owned();
    assert_eq!(
        call("GET", "/api/me", Some(&first), None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        call("GET", "/api/me", Some(&second), None).await.0,
        StatusCode::OK
    );

    // 表示名の変更は直後の読み取りに出る
    let (status, _) = call(
        "PATCH",
        "/api/me",
        Some(&second),
        Some(serde_json::json!({"displayName": "Alice2"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        call("GET", "/api/me", Some(&second), None).await.1["displayName"],
        "Alice2"
    );

    // 地域の移動の直後は、移動前の地域の API が region_mismatch になる
    let (status, _) = call(
        "PATCH",
        "/api/me",
        Some(&second),
        Some(serde_json::json!({"region": "europe"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = call("GET", "/api/me", Some(&second), None).await;
    assert_eq!(
        (status, body["error"].clone()),
        (StatusCode::FORBIDDEN, serde_json::json!("region_mismatch"))
    );
    let (status, _) = call(
        "PATCH",
        "/api/me",
        Some(&second),
        Some(serde_json::json!({"region": "asia"})),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        call("GET", "/api/me", Some(&second), None).await.0,
        StatusCode::OK
    );

    // 段階(2a)：投稿期間・投稿数・ログインの照合をメモリで答えても、書き込み直後の読み取りに反映される
    assert_eq!(
        call("GET", "/api/posting-window/current", Some(&second), None)
            .await
            .1["window"],
        serde_json::Value::Null
    );
    sqlx::query("INSERT INTO posting_windows (id, region, local_date, starts_at, on_time_deadline) VALUES ('w-e2e', 'asia', '2026-11-08', now() - interval '1 second', now() + interval '1 minute')")
        .execute(&pool)
        .await?;
    owner().unwrap().refresh_windows().await;
    let (status, current) = call("GET", "/api/posting-window/current", Some(&second), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(current["window"]["id"], "w-e2e");
    assert_eq!(current["window"]["localDate"], "2026-11-08");
    assert_eq!(
        (current["hasPosted"].clone(), current["canPost"].clone()),
        (serde_json::json!(false), serde_json::json!(true))
    );
    let post = |token: String| {
        let app = app.clone();
        async move {
            let boundary = "ccarch-boundary";
            let mut body = Vec::new();
            for (name, value) in [
                ("visibility", "public"),
                ("location_kind", "none"),
                ("caption", "hi"),
            ] {
                body.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n").as_bytes());
            }
            body.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"a.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n").as_bytes());
            body.extend(include_bytes!("tiny.jpg"));
            body.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
            let request = Request::builder()
                .method("POST")
                .uri("/api/posts")
                .header("authorization", format!("Bearer {token}"))
                .header(
                    "content-type",
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .body(Body::from(body))
                .unwrap();
            let response = app.oneshot(request).await.unwrap();
            let status = response.status();
            let bytes = http_body_util::BodyExt::collect(response.into_body())
                .await
                .unwrap()
                .to_bytes();
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_default(),
            )
        }
    };
    let (status, created) = post(second.clone()).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let current = call("GET", "/api/posting-window/current", Some(&second), None)
        .await
        .1;
    assert_eq!(
        (current["hasPosted"].clone(), current["canPost"].clone()),
        (serde_json::json!(true), serde_json::json!(false))
    );
    // 1日1件：2件目は 409
    assert_eq!(post(second.clone()).await.0, StatusCode::CONFLICT);
    // 自分の投稿がフィードの閲覧可否（今日の投稿あり）に反映される
    assert_eq!(
        call("GET", "/api/feeds/friends", Some(&second), None)
            .await
            .0,
        StatusCode::OK
    );
    // 削除の直後は削除数1・投稿なし・再投稿可
    let post_id = created["id"].as_str().unwrap().to_owned();
    assert_eq!(
        call(
            "DELETE",
            &format!("/api/posts/{post_id}"),
            Some(&second),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    let current = call("GET", "/api/posting-window/current", Some(&second), None)
        .await
        .1;
    assert_eq!(
        (
            current["hasPosted"].clone(),
            current["canPost"].clone(),
            current["deletionCount"].clone()
        ),
        (
            serde_json::json!(false),
            serde_json::json!(true),
            serde_json::json!(1)
        )
    );
    // 次の日付の期間が始まると、その日付の件数で答える
    sqlx::query("UPDATE posting_windows SET ended_at = now() WHERE id = 'w-e2e'")
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO posting_windows (id, region, local_date, starts_at, on_time_deadline) VALUES ('w-e2e-2', 'asia', '2026-11-09', now() - interval '1 second', now() + interval '1 minute')")
        .execute(&pool)
        .await?;
    owner().unwrap().refresh_windows().await;
    let current = call("GET", "/api/posting-window/current", Some(&second), None)
        .await
        .1;
    assert_eq!(current["window"]["id"], "w-e2e-2");
    assert_eq!(current["deletionCount"], 0);
    // 段階(2b)：友達申請・承認・ブロック・解除の直後に友達フィードへ反映される
    let (_, bob) = call(
        "POST",
        "/api/auth/register",
        None,
        Some(serde_json::json!({"username": "bob", "displayName": "Bob", "region": "asia"})),
    )
    .await;
    let bob_id = bob["user"]["id"].as_str().unwrap().to_owned();
    let alice_id = registered["user"]["id"].as_str().unwrap().to_owned();
    let (_, bob_login) = call(
        "POST",
        "/api/auth/login",
        None,
        Some(serde_json::json!({"username": "bob", "secretKey": bob["secretKey"]})),
    )
    .await;
    let bob_token = bob_login["token"].as_str().unwrap().to_owned();
    assert_eq!(post(second.clone()).await.0, StatusCode::CREATED);
    let (status, bob_post) = post(bob_token.clone()).await;
    assert_eq!(status, StatusCode::CREATED);
    let bob_post_id = bob_post["id"].as_str().unwrap().to_owned();
    let friends_feed = |token: String| {
        let call = &call;
        async move {
            let (status, body) = call("GET", "/api/feeds/friends", Some(&token), None).await;
            assert_eq!(status, StatusCode::OK);
            body["items"]
                .as_array()
                .unwrap()
                .iter()
                .map(|item| item["id"].as_str().unwrap().to_owned())
                .collect::<Vec<_>>()
        }
    };
    assert!(friends_feed(second.clone()).await.is_empty());
    let (status, requested) = call(
        "POST",
        "/api/friend-requests",
        Some(&second),
        Some(serde_json::json!({"recipientId": bob_id})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{requested}");
    let relation = requested["relationId"].as_str().unwrap().to_owned();
    assert!(
        friends_feed(second.clone()).await.is_empty(),
        "pending request is not a friendship"
    );
    let (status, accepted) = call(
        "POST",
        &format!("/api/friend-requests/{relation}/accept"),
        Some(&bob_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{accepted}");
    assert_eq!(
        friends_feed(second.clone()).await,
        vec![bob_post_id.clone()]
    );
    // ブロックの直後に消え、解除の直後に（友達関係は解消されているので）出ない
    assert_eq!(
        call(
            "PUT",
            &format!("/api/blocks/{alice_id}"),
            Some(&bob_token),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert!(friends_feed(second.clone()).await.is_empty());
    assert_eq!(
        call(
            "DELETE",
            &format!("/api/blocks/{alice_id}"),
            Some(&bob_token),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert!(friends_feed(second.clone()).await.is_empty());
    // 相互の申請（逆向きの保留中の申請があれば作成で成立）→ 直後に出る → 友達の解除の直後に消える
    let (status, _) = call(
        "POST",
        "/api/friend-requests",
        Some(&bob_token),
        Some(serde_json::json!({"recipientId": alice_id})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, mutual) = call(
        "POST",
        "/api/friend-requests",
        Some(&second),
        Some(serde_json::json!({"recipientId": bob_id})),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{mutual}");
    assert_eq!(
        friends_feed(second.clone()).await,
        vec![bob_post_id.clone()]
    );
    assert_eq!(
        call(
            "DELETE",
            &format!("/api/friendships/{bob_id}"),
            Some(&second),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    assert!(friends_feed(second.clone()).await.is_empty());

    // 誤った鍵のログインは 401（照合はメモリ）
    let (status, _) = call(
        "POST",
        "/api/auth/login",
        None,
        Some(serde_json::json!({"username": "alice", "secretKey": "wrong"})),
    )
    .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    // ログアウトの直後は 401
    assert_eq!(
        call("POST", "/api/auth/logout", Some(&second), None)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call("GET", "/api/me", Some(&second), None).await.0,
        StatusCode::UNAUTHORIZED
    );

    // 退会の直後は 401
    let (_, third) = login().await;
    let third = third["token"].as_str().unwrap().to_owned();
    assert_eq!(
        call("POST", "/api/me/account-deletion", Some(&third), None)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        call("GET", "/api/me", Some(&third), None).await.0,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(login().await.0, StatusCode::UNAUTHORIZED);
    Ok(())
}

// ccarch-N8：持ち主が有効なとき、投稿と期間の開始を並行に流しても、投稿は報告した期間に保存され、
// 1利用者1日1件が守られ、5xx が出ないこと。単独で実行する：N8_DATABASE_URL=… cargo test --lib posts_race_window_open -- --ignored
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires N8_DATABASE_URL; run alone because it enables the process-wide owner"]
async fn posts_race_window_open() -> Result<(), Error> {
    use sha2::{Digest, Sha256};
    let url = std::env::var("N8_DATABASE_URL").map_err(anyhow::Error::from)?;
    let name = format!("n8_{}", uuid::Uuid::new_v4().simple());
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&admin)
        .await?;
    admin.close().await;
    let base = url.rsplit_once('/').unwrap().0.to_owned();
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&format!("{base}/{name}"))
        .await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../sql/001-schema.sql"),
        include_str!("../../../sql/003-image-directory.sql")
    ))
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO administrators (id, username, password_hash) VALUES ('admin', 'admin', $1)",
    )
    .bind(hex::encode(Sha256::digest(b"pw")))
    .execute(&pool)
    .await?;
    // 40人、セッションは直接作る（token = 'tok-<id>'）
    sqlx::raw_sql(
        r#"INSERT INTO users (id, username, secret_key_hash, display_name, region)
           SELECT 'u' || n, 'u' || n, repeat('00', 32), 'u' || n, 'asia' FROM generate_series(1, 40) n;
           INSERT INTO login_sessions (id, user_id, token_hash)
           SELECT 's' || id, id, encode(sha256(convert_to('tok-' || id, 'UTF8')), 'hex') FROM users;"#,
    )
    .execute(&pool)
    .await?;
    enable_owner_like_production();
    let rest = url.trim_start_matches("postgres://");
    let (credentials, address) = rest.split_once('@').unwrap();
    let (user, password) = credentials.split_once(':').unwrap();
    let (host, port) = address.split('/').next().unwrap().split_once(':').unwrap();
    let app = crate::new_server(Config {
        region: "asia".to_owned(),
        db_host: host.to_owned(),
        db_port: port.to_owned(),
        db_user: user.to_owned(),
        db_password: password.to_owned(),
        db_name: name.clone(),
        log_level: "error".to_owned(),
    })
    .await;
    let send = |method: &'static str,
                path: &'static str,
                token: String,
                body: Body,
                content_type: String| {
        let app = app.clone();
        async move {
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", content_type)
                .body(body)
                .unwrap();
            let response = app.oneshot(request).await.unwrap();
            let status = response.status().as_u16();
            let bytes = http_body_util::BodyExt::collect(response.into_body())
                .await
                .unwrap()
                .to_bytes();
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_default(),
            )
        }
    };
    let (_, login) = send(
        "POST",
        "/api/admin/auth/login",
        String::new(),
        Body::from(serde_json::json!({"username": "admin", "password": "pw"}).to_string()),
        "application/json".to_owned(),
    )
    .await;
    let admin_token = login["token"].as_str().unwrap().to_owned();
    let open = |date: &'static str| {
        send(
            "POST",
            "/api/admin/posting-window",
            admin_token.clone(),
            Body::from(serde_json::json!({"region": "asia", "localDate": date}).to_string()),
            "application/json".to_owned(),
        )
    };
    let post = |user: String| {
        let boundary = "b";
        let mut body = Vec::new();
        for (k, v) in [("visibility", "public"), ("location_kind", "none")] {
            body.extend(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n"
                )
                .as_bytes(),
            );
        }
        body.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"a.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n").as_bytes());
        body.extend(include_bytes!("tiny.jpg"));
        body.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
        send(
            "POST",
            "/api/posts",
            format!("tok-{user}"),
            Body::from(body),
            format!("multipart/form-data; boundary={boundary}"),
        )
    };
    assert_eq!(open("2026-11-01").await.0, 201);
    // 検証環境の時計のずれ（DB − アプリ）。大きいと開始直後の投稿が 409 になり、受理数が下がる
    let before = chrono::Utc::now();
    let db_now: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&pool)
        .await?;
    let skew_ms = (db_now - chrono::Utc::now()).num_milliseconds();
    eprintln!(
        "clock skew db-app: {skew_ms}..{}ms",
        (db_now - before).num_milliseconds()
    );
    let mut accepted = 0;
    for round in 0..5 {
        // 開いた期間の starts_at は DB の時計、投稿の posted_at はアプリの時計。検証環境（colima）では DB が
        // 10〜50ms 進んでいて、開いた直後の投稿が posted_at < starts_at で 409 になるため、少し置いてから競わせる
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        let dates = [
            "2026-11-02",
            "2026-11-03",
            "2026-11-04",
            "2026-11-05",
            "2026-11-06",
        ];
        let mut tasks = Vec::new();
        for n in 1..=40 {
            tasks.push(tokio::spawn(post(format!("u{n}"))));
            // 2回目の投稿（同じ日なら 409、日が変わっていれば受理）
            tasks.push(tokio::spawn(post(format!("u{n}"))));
        }
        let started = std::time::Instant::now();
        let (status, opened) = open(dates[round]).await;
        let open_elapsed = started.elapsed();
        assert_eq!(status, 201, "{opened}");
        for task in tasks {
            let (status, body) = task.await.unwrap();
            assert!(
                status == 201 || status == 409,
                "round {round}: {status} {body}"
            );
            if status == 201 {
                accepted += 1;
                let stored: String =
                    sqlx::query_scalar("SELECT posting_window_id FROM posts WHERE id = $1")
                        .bind(body["id"].as_str().unwrap())
                        .fetch_one(&pool)
                        .await?;
                assert_eq!(stored, body["postingWindowId"].as_str().unwrap());
            }
        }
        eprintln!("round {round}: open {open_elapsed:?}");
    }
    let duplicates: i64 = sqlx::query_scalar(
        r#"SELECT count(*) FROM (SELECT p.author_id, w.local_date FROM posts p JOIN posting_windows w ON w.id = p.posting_window_id
           WHERE p.deleted_at IS NULL GROUP BY 1, 2 HAVING count(*) > 1) d"#,
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(duplicates, 0);
    // ccarch-N17：作成時に書いた値で入れたメモリの投稿・件数が、DB から読んだものと一致する
    let state = crate::state::owner().expect("owner enabled");
    let active = load_active_posts(&pool, None).await?;
    assert!(!active.is_empty());
    for post in &active {
        assert_eq!(
            format!("{:?}", state.post_for_test(&post.id)),
            format!("{:?}", Some(post)),
        );
    }
    let dates: Vec<chrono::NaiveDate> = ["2026-11-05", "2026-11-06"]
        .iter()
        .map(|date| date.parse().unwrap())
        .collect();
    let counts = load_day_counts(&pool, &dates, None).await?;
    for n in 1..=40 {
        let author = format!("u{n}");
        for date in &dates {
            let expected = counts
                .iter()
                .find(|(a, d, _, _)| *a == author && d == date)
                .map_or((0, 0), |(_, _, active, deleted)| (*active, *deleted));
            if let Some(memory) = state.day_counts(&author, *date) {
                assert_eq!(memory, expected, "{author} {date}");
            }
        }
    }
    // 終わった期間の投稿は、その期間の終了より前に作られている（作成時刻 ≤ 終了時刻）
    let after_end: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM posts p JOIN posting_windows w ON w.id = p.posting_window_id WHERE w.ended_at IS NOT NULL AND p.created_at > w.ended_at",
    )
    .fetch_one(&pool)
    .await?;
    eprintln!("accepted posts: {accepted}, created after their window ended: {after_end}");
    if skew_ms.abs() <= 50 {
        assert!(accepted >= 40);
    } else {
        // 各回の投稿はほぼすべて開始の直後（ずれの内側）に新しい期間へ入るため、受理数はずれで決まる
        eprintln!("skip the acceptance count: clock skew {skew_ms}ms");
    }
    Ok(())
}

// N8 までの持ち主の経路で、多数の利用者の混在した操作と期間の開始を並行に流しても 5xx・停止が起きないこと。
// 単独で実行する：N8_DATABASE_URL=… cargo test --lib mixed_load_has_no_server_errors -- --ignored
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires N8_DATABASE_URL; run alone because it enables the process-wide owner"]
async fn mixed_load_has_no_server_errors() -> Result<(), Error> {
    use sha2::{Digest, Sha256};
    let url = std::env::var("N8_DATABASE_URL").map_err(anyhow::Error::from)?;
    let name = format!("mixed_{}", uuid::Uuid::new_v4().simple());
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&admin)
        .await?;
    admin.close().await;
    let base = url.rsplit_once('/').unwrap().0.to_owned();
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&format!("{base}/{name}"))
        .await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../sql/001-schema.sql"),
        include_str!("../../../sql/003-image-directory.sql")
    ))
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO administrators (id, username, password_hash) VALUES ('admin', 'admin', $1)",
    )
    .bind(hex::encode(Sha256::digest(b"pw")))
    .execute(&pool)
    .await?;
    sqlx::raw_sql(
        r#"INSERT INTO users (id, username, secret_key_hash, display_name, region)
           SELECT 'u' || n, 'u' || n, repeat('00', 32), 'u' || n, 'asia' FROM generate_series(1, 60) n;
           INSERT INTO login_sessions (id, user_id, token_hash)
           SELECT 's' || id, id, encode(sha256(convert_to('tok-' || id, 'UTF8')), 'hex') FROM users;"#,
    )
    .execute(&pool)
    .await?;
    enable_owner_like_production();
    let rest = url.trim_start_matches("postgres://");
    let (credentials, address) = rest.split_once('@').unwrap();
    let (user, password) = credentials.split_once(':').unwrap();
    let (host, port) = address.split('/').next().unwrap().split_once(':').unwrap();
    let app = crate::new_server(Config {
        region: "asia".to_owned(),
        db_host: host.to_owned(),
        db_port: port.to_owned(),
        db_user: user.to_owned(),
        db_password: password.to_owned(),
        db_name: name.clone(),
        log_level: "error".to_owned(),
    })
    .await;
    let shared_app = app.clone();
    let send =
        move |method: String, path: String, token: String, body: Body, content_type: String| {
            let app = shared_app.clone();
            async move {
                let request = Request::builder()
                    .method(method.as_str())
                    .uri(path.as_str())
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", content_type)
                    .body(body)
                    .unwrap();
                let response = app.oneshot(request).await.unwrap();
                let status = response.status().as_u16();
                let bytes = http_body_util::BodyExt::collect(response.into_body())
                    .await
                    .unwrap()
                    .to_bytes();
                (
                    status,
                    serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_default(),
                )
            }
        };
    let json = |method: &str, path: String, token: String, body: serde_json::Value| {
        send(
            method.to_owned(),
            path,
            token,
            Body::from(body.to_string()),
            "application/json".to_owned(),
        )
    };
    let (_, login) = json(
        "POST",
        "/api/admin/auth/login".to_owned(),
        String::new(),
        serde_json::json!({"username": "admin", "password": "pw"}),
    )
    .await;
    let admin_token = login["token"].as_str().unwrap().to_owned();
    let open = |date: String| {
        json(
            "POST",
            "/api/admin/posting-window".to_owned(),
            admin_token.clone(),
            serde_json::json!({"region": "asia", "localDate": date}),
        )
    };
    assert_eq!(open("2026-11-01".to_owned()).await.0, 201);

    let multipart = |fields: Vec<(&'static str, &'static str)>| {
        let boundary = "b";
        let mut body = Vec::new();
        for (k, v) in fields {
            body.extend(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n"
                )
                .as_bytes(),
            );
        }
        body.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"a.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n").as_bytes());
        body.extend(include_bytes!("tiny.jpg"));
        body.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
        (
            Body::from(body),
            format!("multipart/form-data; boundary={boundary}"),
        )
    };
    let statuses = std::sync::Arc::new(std::sync::Mutex::new(HashMap::<u16, usize>::new()));
    let mut workers = Vec::new();
    for n in 1..=60u32 {
        let send = send.clone();
        let statuses = statuses.clone();
        workers.push(tokio::spawn(async move {
            let me = format!("u{n}");
            let token = format!("tok-{me}");
            let friend = format!("u{}", n % 60 + 1);
            let previous = format!("u{}", (n + 58) % 60 + 1);
            let record = |status: u16| *statuses.lock().unwrap().entry(status).or_default() += 1;
            for step in 0..12u32 {
                let (body, ct) = multipart(vec![
                    (
                        "visibility",
                        if n % 2 == 0 {
                            "friends_of_friends"
                        } else {
                            "public"
                        },
                    ),
                    ("location_kind", "none"),
                ]);
                let (status, post) =
                    send("POST".into(), "/api/posts".into(), token.clone(), body, ct).await;
                record(status);
                let (status, _) = send(
                    "POST".into(),
                    "/api/friend-requests".into(),
                    token.clone(),
                    Body::from(serde_json::json!({"recipientId": friend}).to_string()),
                    "application/json".into(),
                )
                .await;
                record(status);
                // 前の人へも申請する（相互の申請で友達が成立する）
                let (status, _) = send(
                    "POST".into(),
                    "/api/friend-requests".into(),
                    token.clone(),
                    Body::from(serde_json::json!({"recipientId": previous}).to_string()),
                    "application/json".into(),
                )
                .await;
                record(status);
                for feed in ["friends", "public", "friends-of-friends"] {
                    let (status, body) = send(
                        "GET".into(),
                        format!("/api/feeds/{feed}"),
                        token.clone(),
                        Body::empty(),
                        String::new(),
                    )
                    .await;
                    record(status);
                    if let Some(item) = body["items"].as_array().and_then(|items| items.first()) {
                        let id = item["id"].as_str().unwrap_or_default().to_owned();
                        for path in [
                            format!("/api/posts/{id}"),
                            format!("/api/posts/{id}/comments"),
                            format!("/api/posts/{id}/realmojis"),
                        ] {
                            record(
                                send(
                                    "GET".into(),
                                    path,
                                    token.clone(),
                                    Body::empty(),
                                    String::new(),
                                )
                                .await
                                .0,
                            );
                        }
                        record(
                            send(
                                "POST".into(),
                                format!("/api/posts/{id}/comments"),
                                token.clone(),
                                Body::from(serde_json::json!({"body": "hi"}).to_string()),
                                "application/json".into(),
                            )
                            .await
                            .0,
                        );
                        let (body, ct) = multipart(vec![("reactionType", "smile")]);
                        record(
                            send(
                                "POST".into(),
                                format!("/api/posts/{id}/realmojis"),
                                token.clone(),
                                body,
                                ct,
                            )
                            .await
                            .0,
                        );
                    }
                }
                for path in [
                    "/api/posting-window/current",
                    "/api/posts/me/current",
                    "/api/me",
                ] {
                    record(
                        send(
                            "GET".into(),
                            path.to_owned(),
                            token.clone(),
                            Body::empty(),
                            String::new(),
                        )
                        .await
                        .0,
                    );
                }
                if let Some(url) = post["imageUrl"].as_str() {
                    let path = url[url.find("/api/images/").unwrap()..].to_owned();
                    record(
                        send(
                            "GET".into(),
                            path,
                            String::new(),
                            Body::empty(),
                            String::new(),
                        )
                        .await
                        .0,
                    );
                }
                // 受け取った申請を承認する／ときどきブロックと解除
                let (_, requests) = send(
                    "GET".into(),
                    "/api/relationships/friend-requests-received".into(),
                    token.clone(),
                    Body::empty(),
                    String::new(),
                )
                .await;
                let _ = requests;
                if step % 5 == 4 {
                    record(
                        send(
                            "PUT".into(),
                            format!("/api/blocks/{friend}"),
                            token.clone(),
                            Body::empty(),
                            String::new(),
                        )
                        .await
                        .0,
                    );
                    record(
                        send(
                            "DELETE".into(),
                            format!("/api/blocks/{friend}"),
                            token.clone(),
                            Body::empty(),
                            String::new(),
                        )
                        .await
                        .0,
                    );
                }
            }
        }));
    }
    for date in ["2026-11-02", "2026-11-03", "2026-11-04"] {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let (status, body) = open(date.to_owned()).await;
        assert_eq!(status, 201, "{body}");
    }
    let finished = tokio::time::timeout(
        std::time::Duration::from_secs(120),
        futures_util::future::join_all(workers),
    )
    .await;
    assert!(finished.is_ok(), "workers must not stall");
    let statuses = statuses.lock().unwrap().clone();
    eprintln!("statuses: {statuses:?}");
    assert!(statuses.keys().all(|status| *status < 500), "{statuses:?}");
    // 持ち主のメモリと DB が一致している（全利用者の文脈と友達フィードの候補）
    for n in 1..=60 {
        let id = format!("u{n}");
        // E40 以降、期間の読み直しは裏で行う。終わるまでは今日の投稿有無が決まらず None なので待ってから照合する
        let mut memory = None;
        for _ in 0..100 {
            memory = owner().unwrap().viewer_context(&id, true);
            if memory.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let memory = memory.expect("the background window refresh must finish within 2 seconds");
        let mut conn = pool.acquire().await?;
        let friends: HashSet<String> = crate::post::get_friend_ids(&mut *conn, &id)
            .await?
            .into_iter()
            .collect();
        let blocked = crate::post::get_blocked_user_ids(&mut *conn, &id).await?;
        assert_eq!(memory.friends, friends, "{id}");
        assert_eq!(memory.blocked, blocked, "{id}");
    }
    // 反応した利用者（推薦の「友達の反応」）が全投稿で DB と一致し、友達の友達フィードの推薦スコアが
    // 全利用者で DB の式（feed_api の recommendation_scores と同じ SQL）と一致する
    let state = owner().unwrap();
    let mut db_engagers: HashMap<String, HashSet<String>> = HashMap::new();
    for (post_id, user_id) in load_engagers(&pool, None).await? {
        db_engagers.entry(post_id).or_default().insert(user_id);
    }
    let post_ids: Vec<String> = sqlx::query_scalar(
        "SELECT p.id FROM posts p JOIN posting_windows w ON w.id = p.posting_window_id WHERE w.ended_at IS NULL AND p.deleted_at IS NULL",
    )
    .fetch_all(&pool)
    .await?;
    let mut checked = 0;
    for post_id in &post_ids {
        let memory = state.engagers_of(post_id);
        let db = db_engagers.get(post_id).cloned().unwrap_or_default();
        assert_eq!(memory, db, "engagers of {post_id}");
        checked += 1;
    }
    let mut score_checks = 0;
    for n in 1..=60 {
        let id = format!("u{n}");
        let viewer = state.viewer_context(&id, true).unwrap();
        let candidates = state
            .feed_posts(&viewer, "friends-of-friends", None, "")
            .unwrap();
        let filtered: Vec<&crate::post::PostWithAuthor> = candidates
            .iter()
            .filter(|p| {
                viewer.can_view(&p.post)
                    && !viewer.friends.contains(&p.post.author_id)
                    && viewer.friends_of_friends.contains(&p.post.author_id)
            })
            .collect();
        let memory = state.recommendation_scores(&viewer, &filtered);
        let db = crate::feed_api::recommendation_scores_for_test(&pool, &viewer, &filtered).await?;
        assert_eq!(memory, db, "fof scores of {id}");
        score_checks += filtered.len();
    }
    eprintln!("engagers checked: {checked} posts, fof scores checked: {score_checks}");
    Ok(())
}

// 本番規模に近いデータでの読み込み時間（初期化の後の読み直しと起動時）。SCALE_DATABASE_URL を指定したときだけ動く。
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires SCALE_DATABASE_URL"]
async fn load_time_at_scale() -> Result<(), Error> {
    let url = std::env::var("SCALE_DATABASE_URL").map_err(anyhow::Error::from)?;
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect(&url)
        .await?;
    let started = std::time::Instant::now();
    let state = OwnerState::load(pool.clone()).await?;
    let loaded = started.elapsed();
    let started = std::time::Instant::now();
    state.reload().await;
    let reloaded = started.elapsed();
    let started = std::time::Instant::now();
    let mut feeds = 0;
    for n in 1..=500 {
        let id = format!("u{n}");
        if let Some(viewer) = state.viewer_context(&id, true) {
            feeds += state
                .feed_posts(&viewer, "friends", None, "")
                .map(|p| p.len())
                .unwrap_or(0);
        }
    }
    let feed_time = started.elapsed();
    eprintln!(
        "load {loaded:?}, reload {reloaded:?}, 500 friends feeds {feed_time:?} ({feeds} items)"
    );
    assert!(loaded < std::time::Duration::from_secs(5));
    Ok(())
}

// 段階(2g)：持ち主が有効なとき、SSE の通知（開始の INSERT ... RETURNING からメモリへ）が DB の通知行と同じ内容で、
// 開始前から接続していた同じ地域の利用者にだけ届くこと。単独で実行する：N8_DATABASE_URL=… cargo test --lib sse_from_owner_memory -- --ignored
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires N8_DATABASE_URL; run alone because it enables the process-wide owner"]
async fn sse_from_owner_memory_matches_database_rows() -> Result<(), Error> {
    use sha2::{Digest, Sha256};
    let url = std::env::var("N8_DATABASE_URL").map_err(anyhow::Error::from)?;
    let name = format!("sse_{}", uuid::Uuid::new_v4().simple());
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&admin)
        .await?;
    admin.close().await;
    let base = url.rsplit_once('/').unwrap().0.to_owned();
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&format!("{base}/{name}"))
        .await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../sql/001-schema.sql"),
        include_str!("../../../sql/003-image-directory.sql")
    ))
    .execute(&pool)
    .await?;
    sqlx::raw_sql(include_str!("../../../sql/002-indexes.sql"))
        .execute(&pool)
        .await?;
    sqlx::query(
        "INSERT INTO administrators (id, username, password_hash) VALUES ('admin', 'admin', $1)",
    )
    .bind(hex::encode(Sha256::digest(b"pw")))
    .execute(&pool)
    .await?;
    sqlx::raw_sql(
        r#"INSERT INTO users (id, username, secret_key_hash, display_name, region)
           SELECT 'a' || n, 'a' || n, repeat('00', 32), 'a' || n, 'asia' FROM generate_series(1, 20) n;
           INSERT INTO users (id, username, secret_key_hash, display_name, region) VALUES ('e1', 'e1', repeat('00', 32), 'e1', 'europe');
           INSERT INTO login_sessions (id, user_id, token_hash)
           SELECT 's' || id, id, encode(sha256(convert_to('tok-' || id, 'UTF8')), 'hex') FROM users;"#,
    )
    .execute(&pool)
    .await?;
    enable_owner_like_production();
    let rest = url.trim_start_matches("postgres://");
    let (credentials, address) = rest.split_once('@').unwrap();
    let (user, password) = credentials.split_once(':').unwrap();
    let (host, port) = address.split('/').next().unwrap().split_once(':').unwrap();
    let mut apps = HashMap::new();
    for region in ["asia", "europe"] {
        apps.insert(
            region,
            crate::new_server(Config {
                region: region.to_owned(),
                db_host: host.to_owned(),
                db_port: port.to_owned(),
                db_user: user.to_owned(),
                db_password: password.to_owned(),
                db_name: name.clone(),
                log_level: "error".to_owned(),
            })
            .await,
        );
    }
    let sse = |region: &'static str, user: &'static str| {
        let app = apps[region].clone();
        tokio::spawn(async move {
            let request = Request::builder()
                .uri("/api/notifications")
                .header("authorization", format!("Bearer tok-{user}"))
                .body(Body::empty())
                .unwrap();
            let response = app.oneshot(request).await.unwrap();
            let bytes = http_body_util::BodyExt::collect(response.into_body())
                .await
                .unwrap()
                .to_bytes();
            String::from_utf8(bytes.to_vec()).unwrap()
        })
    };
    let waiting: Vec<_> = (1..=10)
        .map(|n| (n, sse("asia", Box::leak(format!("a{n}").into_boxed_str()))))
        .collect();
    let europe = sse("europe", "e1");
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let app = apps["asia"].clone();
    let send_json = |path: &'static str, token: String, body: serde_json::Value| {
        let app = app.clone();
        async move {
            let request = Request::builder()
                .method("POST")
                .uri(path)
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap();
            let response = app.oneshot(request).await.unwrap();
            let status = response.status().as_u16();
            let bytes = http_body_util::BodyExt::collect(response.into_body())
                .await
                .unwrap()
                .to_bytes();
            (
                status,
                serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_default(),
            )
        }
    };
    let (_, login) = send_json(
        "/api/admin/auth/login",
        String::new(),
        serde_json::json!({"username": "admin", "password": "pw"}),
    )
    .await;
    let token = login["token"].as_str().unwrap().to_owned();
    let (status, opened) = send_json(
        "/api/admin/posting-window",
        token.clone(),
        serde_json::json!({"region": "asia", "localDate": "2026-11-08"}),
    )
    .await;
    assert_eq!(status, 201, "{opened}");
    let late = sse("asia", "a11");
    // 通知の行は開始のコミットの後に裏で INSERT される（main 87741d7、E51）。行がそろうまで最大5秒待つ
    for _ in 0..50 {
        let rows: i64 =
            sqlx::query_scalar("SELECT count(*) FROM notifications WHERE posting_window_id = $1")
                .bind(opened["id"].as_str().unwrap())
                .fetch_one(&pool)
                .await?;
        if rows > 0 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    for (n, wait) in waiting {
        let body = tokio::time::timeout(std::time::Duration::from_secs(2), wait)
            .await
            .expect("delivered")
            .unwrap();
        let data: serde_json::Value =
            serde_json::from_str(body.trim().trim_start_matches("data: ")).unwrap();
        let (id, created_at): (String, chrono::DateTime<Utc>) = sqlx::query_as(
            "SELECT id, created_at FROM notifications WHERE user_id = $1 AND posting_window_id = $2",
        )
        .bind(format!("a{n}"))
        .bind(opened["id"].as_str().unwrap())
        .fetch_one(&pool)
        .await?;
        assert_eq!(data["id"], id);
        assert_eq!(data["postingWindowId"], opened["id"]);
        assert_eq!(data["region"], "asia");
        let shown: chrono::DateTime<Utc> = data["createdAt"].as_str().unwrap().parse().unwrap();
        assert_eq!(shown, created_at);
    }
    tokio::time::sleep(std::time::Duration::from_millis(800)).await;
    assert!(
        !late.is_finished(),
        "connected after the open: nothing to deliver"
    );
    assert!(!europe.is_finished(), "other region: nothing to deliver");
    Ok(())
}

// E37（#50521）の最小の再現：門（読み）の前で DB 接続を持って待つ投稿が積まれている最中に開始が門（書き）を取ると、
// 開始が門の下で DB 接続を待てば循環待ちになる。小さなプール（ISUREAL_DB_MAX_CONNS=4 など）で、200人の同時投稿の
// 最中に開始を入れ、20秒以内に全要求が 5xx なしで終わることを確かめる。単独で実行する：
//   ISUREAL_DB_MAX_CONNS=4 N8_DATABASE_URL=… cargo test --lib open_during_post_burst -- --ignored
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "requires N8_DATABASE_URL; run alone because it enables the process-wide owner"]
async fn open_during_post_burst_does_not_stall_with_small_pool() -> Result<(), Error> {
    use sha2::{Digest, Sha256};
    let url = std::env::var("N8_DATABASE_URL").map_err(anyhow::Error::from)?;
    let name = format!("burst_{}", uuid::Uuid::new_v4().simple());
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&admin)
        .await?;
    admin.close().await;
    let base = url.rsplit_once('/').unwrap().0.to_owned();
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&format!("{base}/{name}"))
        .await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../sql/001-schema.sql"),
        include_str!("../../../sql/003-image-directory.sql")
    ))
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO administrators (id, username, password_hash) VALUES ('admin', 'admin', $1)",
    )
    .bind(hex::encode(Sha256::digest(b"pw")))
    .execute(&pool)
    .await?;
    sqlx::raw_sql(
        r#"INSERT INTO users (id, username, secret_key_hash, display_name, region)
           SELECT 'u' || n, 'u' || n, repeat('00', 32), 'u' || n, 'asia' FROM generate_series(1, 200) n;
           INSERT INTO login_sessions (id, user_id, token_hash)
           SELECT 's' || id, id, encode(sha256(convert_to('tok-' || id, 'UTF8')), 'hex') FROM users;"#,
    )
    .execute(&pool)
    .await?;
    // 本番と同じく、持ち主は new_server が地域のアプリのプール（投稿と同じプール）で有効にする
    // SAFETY: このテストは単独で実行する（環境変数はプロセス全体）
    unsafe {
        std::env::set_var("ISUREAL_STATE_OWNER", "1");
        std::env::set_var(
            "ISUREAL_SERVERS",
            "0.0.0.0:0=asia,127.0.0.1:0=europe,127.0.0.1:0=america",
        );
    }
    let rest = url.trim_start_matches("postgres://");
    let (credentials, address) = rest.split_once('@').unwrap();
    let (user, password) = credentials.split_once(':').unwrap();
    let (host, port) = address.split('/').next().unwrap().split_once(':').unwrap();
    let app = crate::new_server(Config {
        region: "asia".to_owned(),
        db_host: host.to_owned(),
        db_port: port.to_owned(),
        db_user: user.to_owned(),
        db_password: password.to_owned(),
        db_name: name.clone(),
        log_level: "error".to_owned(),
    })
    .await;
    let shared = app.clone();
    let send = move |method: &'static str,
                     path: &'static str,
                     token: String,
                     body: Body,
                     content_type: String| {
        let app = shared.clone();
        async move {
            let request = Request::builder()
                .method(method)
                .uri(path)
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", content_type)
                .body(body)
                .unwrap();
            let response = app.oneshot(request).await.unwrap();
            response.status().as_u16()
        }
    };
    let open = |date: &'static str, token: String| {
        let send = send.clone();
        async move {
            send(
                "POST",
                "/api/admin/posting-window",
                token,
                Body::from(serde_json::json!({"region": "asia", "localDate": date}).to_string()),
                "application/json".to_owned(),
            )
            .await
        }
    };
    let login = {
        let app = app.clone();
        let request = Request::builder()
            .method("POST")
            .uri("/api/admin/auth/login")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({"username": "admin", "password": "pw"}).to_string(),
            ))
            .unwrap();
        let response = app.oneshot(request).await.unwrap();
        let bytes = http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap()
            .to_bytes();
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    assert!(
        owner().is_some(),
        "owner enabled by new_server with the app pool"
    );
    assert_eq!(open("2026-11-01", login.clone()).await, 201);
    let post = |n: u32| {
        let send = send.clone();
        let boundary = "b";
        let mut body = Vec::new();
        for (k, v) in [("visibility", "public"), ("location_kind", "none")] {
            body.extend(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n"
                )
                .as_bytes(),
            );
        }
        body.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"a.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n").as_bytes());
        body.extend(include_bytes!("tiny.jpg"));
        body.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
        async move {
            send(
                "POST",
                "/api/posts",
                format!("tok-u{n}"),
                Body::from(body),
                format!("multipart/form-data; boundary={boundary}"),
            )
            .await
        }
    };
    for (round, date) in ["2026-11-02", "2026-11-03", "2026-11-04"]
        .into_iter()
        .enumerate()
    {
        let tasks: Vec<_> = (1..=200).map(|n| tokio::spawn(post(n))).collect();
        tokio::time::sleep(std::time::Duration::from_millis(3)).await;
        let opened = tokio::spawn(open(date, login.clone()));
        let all = async {
            let mut statuses = HashMap::<u16, usize>::new();
            for task in tasks {
                *statuses.entry(task.await.unwrap()).or_default() += 1;
            }
            (opened.await.unwrap(), statuses)
        };
        let (open_status, statuses) = tokio::time::timeout(std::time::Duration::from_secs(20), all)
            .await
            .expect("posts and the open must finish (no circular wait on the pool)");
        eprintln!("round {round}: open {open_status}, posts {statuses:?}");
        assert_eq!(open_status, 201);
        assert!(statuses.keys().all(|s| *s < 500), "{statuses:?}");
    }
    Ok(())
}

// ccarch-N15 の計測：200人が実際の大きさの JPEG（BURST_JPEG のファイル）で同時に投稿し、同時に200件の友達フィードを読む。
// 投稿と友達フィードの応答時間の分布を出す。ISUREAL_JPEG_CONCURRENCY を変えて比べる。単独で実行する。
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires N8_DATABASE_URL and BURST_JPEG; run alone"]
async fn jpeg_burst_latency() -> Result<(), Error> {
    use sha2::{Digest, Sha256};
    let url = std::env::var("N8_DATABASE_URL").map_err(anyhow::Error::from)?;
    let photo = std::fs::read(std::env::var("BURST_JPEG").map_err(anyhow::Error::from)?)
        .map_err(anyhow::Error::from)?;
    let name = format!("jpeg_{}", uuid::Uuid::new_v4().simple());
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&admin)
        .await?;
    admin.close().await;
    let base = url.rsplit_once('/').unwrap().0.to_owned();
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&format!("{base}/{name}"))
        .await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../sql/001-schema.sql"),
        include_str!("../../../sql/003-image-directory.sql")
    ))
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO administrators (id, username, password_hash) VALUES ('admin', 'admin', $1)",
    )
    .bind(hex::encode(Sha256::digest(b"pw")))
    .execute(&pool)
    .await?;
    sqlx::raw_sql(
        r#"INSERT INTO users (id, username, secret_key_hash, display_name, region)
           SELECT 'u' || n, 'u' || n, repeat('00', 32), 'u' || n, 'asia' FROM generate_series(1, 200) n;
           INSERT INTO login_sessions (id, user_id, token_hash)
           SELECT 's' || id, id, encode(sha256(convert_to('tok-' || id, 'UTF8')), 'hex') FROM users;
           INSERT INTO friendships (id, user_low_id, user_high_id)
           SELECT 'f' || a || '-' || b, least('u' || a, 'u' || b), greatest('u' || a, 'u' || b)
           FROM generate_series(1, 200) a, generate_series(1, 200) b WHERE a < b AND (b - a) % 20 = 0;"#,
    )
    .execute(&pool)
    .await?;
    // SAFETY: 単独で実行するテスト。持ち主は本番と同じく new_server がアプリのプールで有効にする
    unsafe {
        std::env::set_var("ISUREAL_STATE_OWNER", "1");
        std::env::set_var(
            "ISUREAL_SERVERS",
            "0.0.0.0:0=asia,127.0.0.1:0=europe,127.0.0.1:0=america",
        );
    }
    let rest = url.trim_start_matches("postgres://");
    let (credentials, address) = rest.split_once('@').unwrap();
    let (user, password) = credentials.split_once(':').unwrap();
    let (host, port) = address.split('/').next().unwrap().split_once(':').unwrap();
    let app = crate::new_server(Config {
        region: "asia".to_owned(),
        db_host: host.to_owned(),
        db_port: port.to_owned(),
        db_user: user.to_owned(),
        db_password: password.to_owned(),
        db_name: name.clone(),
        log_level: "error".to_owned(),
    })
    .await;
    let send = {
        let app = app.clone();
        move |method: &'static str,
              path: &'static str,
              token: String,
              body: Body,
              content_type: String| {
            let app = app.clone();
            async move {
                let started = std::time::Instant::now();
                let request = Request::builder()
                    .method(method)
                    .uri(path)
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", content_type)
                    .body(body)
                    .unwrap();
                let response = app.oneshot(request).await.unwrap();
                let status = response.status().as_u16();
                let _ = http_body_util::BodyExt::collect(response.into_body()).await;
                (status, started.elapsed().as_secs_f64() * 1000.0)
            }
        }
    };
    let login = {
        let request = Request::builder()
            .method("POST")
            .uri("/api/admin/auth/login")
            .header("content-type", "application/json")
            .body(Body::from(
                serde_json::json!({"username": "admin", "password": "pw"}).to_string(),
            ))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let bytes = http_body_util::BodyExt::collect(response.into_body())
            .await
            .unwrap()
            .to_bytes();
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let (status, _) = send(
        "POST",
        "/api/admin/posting-window",
        login,
        Body::from(serde_json::json!({"region": "asia", "localDate": "2026-11-08"}).to_string()),
        "application/json".to_owned(),
    )
    .await;
    assert_eq!(status, 201);
    // 検証環境の時計のずれ（DB が進む）を越えてから投稿する
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let boundary = "b";
    let mut body = Vec::new();
    for (k, v) in [("visibility", "public"), ("location_kind", "none")] {
        body.extend(
            format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n")
                .as_bytes(),
        );
    }
    body.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"a.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n").as_bytes());
    body.extend(&photo);
    body.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
    let body = bytes::Bytes::from(body);
    let started = std::time::Instant::now();
    let posts: Vec<_> = (1..=200)
        .map(|n| {
            let send = send.clone();
            let body = body.clone();
            tokio::spawn(async move {
                send(
                    "POST",
                    "/api/posts",
                    format!("tok-u{n}"),
                    Body::from(body),
                    format!("multipart/form-data; boundary={boundary}"),
                )
                .await
            })
        })
        .collect();
    // 投稿の集中の最中に、友達フィード（軽い要求）を読む
    let feeds: Vec<_> = (1..=200)
        .map(|n| {
            let send = send.clone();
            tokio::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis((n % 50) * 4)).await;
                send(
                    "GET",
                    "/api/feeds/friends",
                    format!("tok-u{n}"),
                    Body::empty(),
                    String::new(),
                )
                .await
            })
        })
        .collect();
    let mut post_ms = Vec::new();
    for task in posts {
        let (status, ms) = task.await.unwrap();
        assert_eq!(status, 201);
        post_ms.push(ms);
    }
    let mut feed_ms = Vec::new();
    for task in feeds {
        let (status, ms) = task.await.unwrap();
        assert_eq!(status, 200);
        feed_ms.push(ms);
    }
    let total = started.elapsed().as_secs_f64() * 1000.0;
    let summary = |label: &str, values: &mut Vec<f64>| {
        values.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let pick = |q: f64| values[((values.len() as f64 - 1.0) * q) as usize];
        let mean = values.iter().sum::<f64>() / values.len() as f64;
        eprintln!(
            "{label}: mean {mean:.0}ms p50 {:.0} p90 {:.0} p99 {:.0} max {:.0}",
            pick(0.5),
            pick(0.9),
            pick(0.99),
            pick(1.0)
        );
    };
    eprintln!(
        "ISUREAL_JPEG_CONCURRENCY={} total {total:.0}ms",
        std::env::var("ISUREAL_JPEG_CONCURRENCY").unwrap_or_else(|_| "(default)".to_owned())
    );
    summary("posts", &mut post_ms);
    summary("feeds", &mut feed_ms);
    Ok(())
}

/// メモリの engagers を照合する DB の式（旧 `load_engagers` の UNION）。refactor-R1 で本体は
/// `load_interactions` の行から engagers を作るようにしたので、照合には別に書いた式を使う。
async fn load_engagers(db: &PgPool, post_id: Option<&str>) -> Result<Vec<(String, String)>, Error> {
    Ok(sqlx::query_as(
        r#"
   SELECT r.post_id, r.reactor_id FROM realmojis r
   JOIN posts p ON p.id = r.post_id JOIN posting_windows w ON w.id = p.posting_window_id AND w.ended_at IS NULL
   WHERE r.replaced_at IS NULL AND r.deleted_at IS NULL AND ($1::text IS NULL OR r.post_id = $1)
   UNION
   SELECT c.post_id, c.author_id FROM comments c
   JOIN posts p ON p.id = c.post_id JOIN posting_windows w ON w.id = p.posting_window_id AND w.ended_at IS NULL
   WHERE c.deleted_at IS NULL AND ($1::text IS NULL OR c.post_id = $1)
  "#,
    )
    .bind(post_id)
    .fetch_all(db)
    .await?)
}

// ccarch-N18（H1-ccarch）の計測：100人が同じ投稿者の1つの投稿へ同時に RealMoji とコメントを送る。
// 応答時間の分布と、最後にメモリの一覧・反応者が DB と一致することを確かめる。単独で実行する：
//   N8_DATABASE_URL=… cargo test --release --lib interaction_burst_on_one_author -- --ignored --nocapture
#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires N8_DATABASE_URL; run alone"]
async fn interaction_burst_on_one_author() -> Result<(), Error> {
    use sha2::{Digest, Sha256};
    let url = std::env::var("N8_DATABASE_URL").map_err(anyhow::Error::from)?;
    let name = format!("react_{}", uuid::Uuid::new_v4().simple());
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    sqlx::query(&format!("CREATE DATABASE {name}"))
        .execute(&admin)
        .await?;
    admin.close().await;
    let base = url.rsplit_once('/').unwrap().0.to_owned();
    let pool = PgPoolOptions::new()
        .max_connections(4)
        .connect(&format!("{base}/{name}"))
        .await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../sql/001-schema.sql"),
        include_str!("../../../sql/003-image-directory.sql")
    ))
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO administrators (id, username, password_hash) VALUES ('admin', 'admin', $1)",
    )
    .bind(hex::encode(Sha256::digest(b"pw")))
    .execute(&pool)
    .await?;
    // u0 が投稿者、u1〜u100 は全員 u0 の友達
    sqlx::raw_sql(
        r#"INSERT INTO users (id, username, secret_key_hash, display_name, region)
           SELECT 'u' || n, 'u' || n, repeat('00', 32), 'u' || n, 'asia' FROM generate_series(0, 100) n;
           INSERT INTO login_sessions (id, user_id, token_hash)
           SELECT 's' || id, id, encode(sha256(convert_to('tok-' || id, 'UTF8')), 'hex') FROM users;
           INSERT INTO friendships (id, user_low_id, user_high_id)
           SELECT 'f' || n, least('u0', 'u' || n), greatest('u0', 'u' || n) FROM generate_series(1, 100) n;"#,
    )
    .execute(&pool)
    .await?;
    enable_owner_like_production();
    let rest = url.trim_start_matches("postgres://");
    let (credentials, address) = rest.split_once('@').unwrap();
    let (user, password) = credentials.split_once(':').unwrap();
    let (host, port) = address.split('/').next().unwrap().split_once(':').unwrap();
    let app = crate::new_server(Config {
        region: "asia".to_owned(),
        db_host: host.to_owned(),
        db_port: port.to_owned(),
        db_user: user.to_owned(),
        db_password: password.to_owned(),
        db_name: name.clone(),
        log_level: "error".to_owned(),
    })
    .await;
    let send = {
        let app = app.clone();
        move |method: &'static str,
              path: String,
              token: String,
              body: Body,
              content_type: String| {
            let app = app.clone();
            async move {
                let started = std::time::Instant::now();
                let request = Request::builder()
                    .method(method)
                    .uri(path)
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", content_type)
                    .body(body)
                    .unwrap();
                let response = app.oneshot(request).await.unwrap();
                let status = response.status().as_u16();
                let bytes = http_body_util::BodyExt::collect(response.into_body())
                    .await
                    .unwrap()
                    .to_bytes();
                (
                    status,
                    serde_json::from_slice::<serde_json::Value>(&bytes).unwrap_or_default(),
                    started.elapsed().as_secs_f64() * 1000.0,
                )
            }
        }
    };
    let (_, login, _) = send(
        "POST",
        "/api/admin/auth/login".to_owned(),
        String::new(),
        Body::from(serde_json::json!({"username": "admin", "password": "pw"}).to_string()),
        "application/json".to_owned(),
    )
    .await;
    let admin_token = login["token"].as_str().unwrap().to_owned();
    let (status, _, _) = send(
        "POST",
        "/api/admin/posting-window".to_owned(),
        admin_token,
        Body::from(serde_json::json!({"region": "asia", "localDate": "2026-11-08"}).to_string()),
        "application/json".to_owned(),
    )
    .await;
    assert_eq!(status, 201);
    // 検証環境の時計のずれ（DB が進む）を越えてから投稿する
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let boundary = "b";
    let multipart = |fields: &[(&str, &str)]| {
        let mut body = Vec::new();
        for (k, v) in fields {
            body.extend(
                format!(
                    "--{boundary}\r\nContent-Disposition: form-data; name=\"{k}\"\r\n\r\n{v}\r\n"
                )
                .as_bytes(),
            );
        }
        body.extend(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"a.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n").as_bytes());
        body.extend(include_bytes!("tiny.jpg"));
        body.extend(format!("\r\n--{boundary}--\r\n").as_bytes());
        bytes::Bytes::from(body)
    };
    let content_type = format!("multipart/form-data; boundary={boundary}");
    let (status, posted, _) = send(
        "POST",
        "/api/posts".to_owned(),
        "tok-u0".to_owned(),
        Body::from(multipart(&[
            ("visibility", "friends"),
            ("location_kind", "none"),
        ])),
        content_type.clone(),
    )
    .await;
    assert_eq!(status, 201, "{posted}");
    let post_id = posted["id"].as_str().unwrap().to_owned();
    // 反応する人も、その日に投稿していないと他人の投稿に反応できない（仕様）。先に全員が投稿する
    let own_post = multipart(&[("visibility", "friends"), ("location_kind", "none")]);
    let mut setup = Vec::new();
    for n in 1..=100 {
        let send = send.clone();
        let body = own_post.clone();
        let content_type = content_type.clone();
        setup.push(tokio::spawn(async move {
            send(
                "POST",
                "/api/posts".to_owned(),
                format!("tok-u{n}"),
                Body::from(body),
                content_type,
            )
            .await
        }));
    }
    for task in setup {
        let (status, body, _) = task.await.unwrap();
        assert_eq!(status, 201, "{body}");
    }
    let realmoji_body = multipart(&[("reactionType", "smile")]);
    let started = std::time::Instant::now();
    let mut tasks = Vec::new();
    for n in 1..=100 {
        let send = send.clone();
        let body = realmoji_body.clone();
        let content_type = content_type.clone();
        let post_id = post_id.clone();
        tasks.push(tokio::spawn(async move {
            let realmoji = send(
                "POST",
                format!("/api/posts/{post_id}/realmojis"),
                format!("tok-u{n}"),
                Body::from(body),
                content_type,
            );
            let comment = send(
                "POST",
                format!("/api/posts/{post_id}/comments"),
                format!("tok-u{n}"),
                Body::from(serde_json::json!({"body": format!("nice {n}")}).to_string()),
                "application/json".to_owned(),
            );
            let (realmoji, comment) = tokio::join!(realmoji, comment);
            (realmoji, comment)
        }));
    }
    let mut realmoji_ms = Vec::new();
    let mut comment_ms = Vec::new();
    for task in tasks {
        let ((rs, rb, rms), (cs, cb, cms)) = task.await.unwrap();
        assert_eq!(rs, 201, "{rb}");
        assert_eq!(cs, 201, "{cb}");
        realmoji_ms.push(rms);
        comment_ms.push(cms);
    }
    let total = started.elapsed().as_secs_f64() * 1000.0;
    let summary = |label: &str, values: &mut Vec<f64>| {
        values.sort_by(|a, b| a.partial_cmp(b).unwrap());
        let pick = |q: f64| values[((values.len() as f64 - 1.0) * q) as usize];
        let mean = values.iter().sum::<f64>() / values.len() as f64;
        eprintln!(
            "{label}: mean {mean:.0}ms p50 {:.0} p90 {:.0} max {:.0}",
            pick(0.5),
            pick(0.9),
            pick(1.0)
        );
    };
    eprintln!("interactions total {total:.0}ms");
    summary("realmojis", &mut realmoji_ms);
    summary("comments", &mut comment_ms);
    // メモリの一覧・反応者が DB と一致する（N18 の書いた行での更新）
    let state = crate::state::owner().expect("owner enabled");
    // メモリの一覧をページでたどり、DB の現在の行の ID の集合と一致することを確かめる
    let mut memory_realmoji_ids = std::collections::BTreeSet::new();
    let mut cursor: Option<(chrono::DateTime<Utc>, String)> = None;
    loop {
        let page = state
            .post_realmojis(
                &post_id,
                cursor.as_ref().map(|c| c.0),
                cursor.as_ref().map_or("", |c| c.1.as_str()),
            )
            .expect("in memory");
        let more = page.len() > 50;
        for r in page.iter().take(50) {
            memory_realmoji_ids.insert(r.real_moji.id.clone());
        }
        if !more {
            break;
        }
        let last = &page[49].real_moji;
        cursor = Some((last.created_at, last.id.clone()));
    }
    let mut memory_comment_ids = std::collections::BTreeSet::new();
    let mut cursor: Option<(chrono::DateTime<Utc>, String)> = None;
    loop {
        let page = state
            .post_comments(
                &post_id,
                cursor.as_ref().map(|c| c.0),
                cursor.as_ref().map_or("", |c| c.1.as_str()),
            )
            .expect("in memory");
        let more = page.len() > 50;
        for c in page.iter().take(50) {
            memory_comment_ids.insert(c.comment.id.clone());
        }
        if !more {
            break;
        }
        let last = &page[49].comment;
        cursor = Some((last.created_at, last.id.clone()));
    }
    let db_realmoji_ids: std::collections::BTreeSet<String> = sqlx::query_scalar(
        "SELECT id FROM realmojis WHERE post_id = $1 AND replaced_at IS NULL AND deleted_at IS NULL",
    )
    .bind(&post_id)
    .fetch_all(&pool)
    .await?
    .into_iter()
    .collect();
    let db_comment_ids: std::collections::BTreeSet<String> =
        sqlx::query_scalar("SELECT id FROM comments WHERE post_id = $1 AND deleted_at IS NULL")
            .bind(&post_id)
            .fetch_all(&pool)
            .await?
            .into_iter()
            .collect();
    assert_eq!(memory_realmoji_ids, db_realmoji_ids);
    assert_eq!(memory_comment_ids, db_comment_ids);
    assert_eq!(db_realmoji_ids.len(), 100);
    assert_eq!(db_comment_ids.len(), 100);
    assert_eq!(state.engagers_of(&post_id).len(), 100);
    Ok(())
}

// T05（architect P-memories-mem）：Memories のメモリ版が SQL 版（list_memories）と同じ応答を返すこと。
// ISUREAL_MEMORIES_MEM を有効にするので単独で実行する：
// STATE_TEST_DATABASE_URL=... cargo test --lib memories_from_memory_match_sql -- --ignored --test-threads=1
async fn assert_memories_match(
    pool: &PgPool,
    state: &OwnerState,
    user: &str,
    start: NaiveDate,
    end: NaiveDate,
) -> Result<usize, Error> {
    let mut before: Option<(DateTime<Utc>, String)> = None;
    let mut pages = 0;
    loop {
        let (at, id) = before.clone().map_or((None, String::new()), |(at, id)| (Some(at), id));
        // 署名 URL の exp は60秒単位なので、分の境目をまたいだら1回だけ取り直す
        let mut attempt = 0;
        let (expected, actual) = loop {
            let expected = crate::memory_api::list_memories(
                &mut *pool.acquire().await?,
                user,
                start,
                end,
                at,
                &id,
            )
            .await?;
            let actual = state
                .memories_page(user, start, end, at, &id)
                .await?
                .expect("ISUREAL_MEMORIES_MEM=1");
            let expected = serde_json::to_value(&expected).unwrap();
            let actual = serde_json::to_value(&actual).unwrap();
            if expected == actual || attempt == 1 {
                break (expected, actual);
            }
            attempt += 1;
        };
        assert_eq!(actual, expected, "{user} {start}..{end} before {before:?}");
        pages += 1;
        if expected["hasMore"] != serde_json::Value::Bool(true) {
            return Ok(pages);
        }
        let last = expected["items"].as_array().unwrap().last().unwrap().clone();
        let at: DateTime<Utc> = last["postedAt"].as_str().unwrap().parse().unwrap();
        before = Some((at, last["id"].as_str().unwrap().to_owned()));
    }
}

async fn assert_all_memories_match(pool: &PgPool, state: &OwnerState) -> Result<(), Error> {
    let d = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).unwrap();
    // 2026-11 は120件で3ページ（51件目で hasMore、カーソルで続き）
    assert_eq!(
        assert_memories_match(pool, state, "a", d(2026, 11, 1), d(2026, 12, 1)).await?,
        3
    );
    // 月・日付の境界、空の日、別の作者
    assert_memories_match(pool, state, "a", d(2026, 10, 1), d(2026, 11, 1)).await?;
    assert_memories_match(pool, state, "a", d(2026, 10, 31), d(2026, 11, 1)).await?;
    assert_memories_match(pool, state, "a", d(2026, 11, 1), d(2026, 11, 2)).await?;
    assert_memories_match(pool, state, "a", d(2026, 11, 2), d(2026, 11, 3)).await?;
    assert_memories_match(pool, state, "b", d(2026, 10, 1), d(2026, 11, 1)).await?;
    Ok(())
}

#[tokio::test]
#[ignore = "requires STATE_TEST_DATABASE_URL; run alone because it enables ISUREAL_MEMORIES_MEM"]
async fn memories_from_memory_match_sql() -> Result<(), Error> {
    // SAFETY: run alone (see above); the flag is read once by a LazyLock.
    unsafe { std::env::set_var("ISUREAL_MEMORIES_MEM", "1") };
    let pool = schema_pool().await?;
    sqlx::raw_sql(
        r#"
   INSERT INTO posting_windows (id, region, local_date, starts_at, on_time_deadline, ended_at) VALUES
     ('w-1031', 'asia', '2026-10-31', '2026-10-31 03:00Z', '2026-10-31 03:02Z', '2026-10-31 04:00Z'),
     ('w-1101', 'asia', '2026-11-01', '2026-11-01 03:00Z', '2026-11-01 03:02Z', '2026-11-01 04:00Z');
   -- 120件（同じ posted_at の組を含む）で3ページ、期限後の投稿（late）を含む
   INSERT INTO posts (id, author_id, posting_window_id, image_id, caption, visibility, location_kind, posted_at)
   SELECT 'p' || lpad(g::text, 3, '0'), 'a', 'w-1101', 'img-p' || g, 'c' || g, 'friends', 'none',
          timestamptz '2026-11-01 03:01:00Z' + (g / 2) * interval '1 second'
   FROM generate_series(1, 120) g;
   INSERT INTO posts (id, author_id, posting_window_id, image_id, caption, visibility, location_kind,
                      latitude, longitude, locality, posted_at, deleted_at) VALUES
     ('q1', 'a', 'w-1031', 'img-q1', 'late', 'public', 'point', 35.5, 139.25, 'Tokyo', '2026-10-31 03:05:00.123456Z', NULL),
     ('q2', 'a', 'w-1031', 'img-q2', 'deleted', 'public', 'none', NULL, NULL, NULL, '2026-10-31 03:06:00Z', now()),
     ('qb', 'b', 'w-1031', 'img-qb', 'other author', 'public', 'none', NULL, NULL, NULL, '2026-10-31 03:01:00Z', NULL);
   INSERT INTO realmojis (id, post_id, reactor_id, image_id, reaction_type, created_at, replaced_at, deleted_at) VALUES
     ('r1', 'p001', 'b', 'img-r1', 'like', '2026-11-01 03:10Z', NULL, NULL),
     ('r0', 'p001', 'b', 'img-r0', 'smile', '2026-11-01 03:09Z', '2026-11-01 03:10Z', NULL),
     ('r2', 'p001', 'gone', 'img-r2', 'heart', '2026-11-01 03:11Z', NULL, NULL),
     ('r3', 'q1', 'b', 'img-r3', 'laugh', '2026-10-31 03:20Z', NULL, now()),
     ('r4', 'q1', 'a', 'img-r4', 'instant', '2026-10-31 03:21Z', NULL, NULL);
   INSERT INTO comments (id, post_id, author_id, body, created_at, deleted_at) VALUES
     ('c1', 'p001', 'b', 'hello', '2026-11-01 03:12Z', NULL),
     ('c2', 'p001', 'gone', 'hidden', '2026-11-01 03:13Z', NULL),
     ('c3', 'p001', 'b', 'deleted', '2026-11-01 03:14Z', now()),
     ('c4', 'q1', 'a', 'self', '2026-10-31 03:22Z', NULL);
  "#,
    )
    .execute(&pool)
    .await?;
    let state = OwnerState::load(pool.clone()).await?;
    let d = |y, m, day| NaiveDate::from_ymd_opt(y, m, day).unwrap();
    // 初回（SQL から読み込む）と2回目（メモリ）
    assert_all_memories_match(&pool, &state).await?;
    assert_all_memories_match(&pool, &state).await?;
    // マイクロ秒より細かいカーソル（sqlx はマイクロ秒で送る）
    let q1_at: DateTime<Utc> = "2026-10-31T03:05:00.123456500Z".parse().unwrap();
    for (at, id) in [(q1_at, "q1"), (q1_at, "q0"), (q1_at, "q2")] {
        let expected = crate::memory_api::list_memories(
            &mut *pool.acquire().await?, "a", d(2026, 10, 1), d(2026, 11, 1), Some(at), id,
        )
        .await?;
        let actual = state
            .memories_page("a", d(2026, 10, 1), d(2026, 11, 1), Some(at), id)
            .await?
            .unwrap();
        assert_eq!(
            serde_json::to_value(&actual).unwrap(),
            serde_json::to_value(&expected).unwrap(),
            "cursor {at} {id}"
        );
    }

    // 過去の投稿へのコメント追加・削除（Inner に無い投稿：refresh_engagement の経路）
    sqlx::query("INSERT INTO comments (id, post_id, author_id, body, created_at) VALUES ('c5', 'p120', 'b', 'late comment', now())")
        .execute(&pool).await?;
    state.refresh_engagement("p120").await;
    assert_all_memories_match(&pool, &state).await?;
    sqlx::query("UPDATE comments SET deleted_at = now() WHERE id = 'c1'").execute(&pool).await?;
    state.refresh_engagement("p001").await;
    assert_all_memories_match(&pool, &state).await?;
    // RealMoji の差し替え・削除
    sqlx::query("UPDATE realmojis SET replaced_at = now() WHERE id = 'r1'").execute(&pool).await?;
    sqlx::query("INSERT INTO realmojis (id, post_id, reactor_id, image_id, reaction_type, created_at) VALUES ('r5', 'p001', 'b', 'img-r5', 'surprise', now())")
        .execute(&pool).await?;
    state.refresh_engagement("p001").await;
    assert_all_memories_match(&pool, &state).await?;
    sqlx::query("UPDATE realmojis SET deleted_at = now() WHERE id = 'r4'").execute(&pool).await?;
    state.refresh_engagement("q1").await;
    assert_all_memories_match(&pool, &state).await?;
    // プロフィール変更・退会（応答の時に Inner.users から引く）
    sqlx::query("UPDATE users SET display_name = 'B2', bio = 'new' WHERE id = 'b'").execute(&pool).await?;
    state.refresh_user("b").await;
    assert_all_memories_match(&pool, &state).await?;
    sqlx::query("UPDATE users SET status = 'deleted', deleted_at = now() WHERE id = 'b'").execute(&pool).await?;
    state.refresh_user("b").await;
    assert_all_memories_match(&pool, &state).await?;
    // 過去の投稿の更新・削除（after_post_write と同じ順）
    sqlx::query("UPDATE posts SET caption = 'edited' WHERE id = 'p050'").execute(&pool).await?;
    state.memories_post_changed("a");
    assert_all_memories_match(&pool, &state).await?;
    sqlx::query("UPDATE posts SET deleted_at = now() WHERE id = 'p120'").execute(&pool).await?;
    state.memories_post_changed("a");
    assert_all_memories_match(&pool, &state).await?;
    // 有効な期間の新しい投稿（record_created_post）と、その投稿への RealMoji・コメント（record_* の経路）
    sqlx::query("INSERT INTO posts (id, author_id, posting_window_id, image_id, caption, visibility, location_kind, posted_at) VALUES ('n1', 'a', 'w-asia', 'img-n1', 'today', 'friends', 'none', now())")
        .execute(&pool).await?;
    let created = crate::post::get_post(&pool, "n1").await?;
    state.record_created_post(&created).await;
    assert_memories_match(&pool, &state, "a", d(2026, 11, 7), d(2026, 11, 8)).await?;
    let reaction: crate::realmoji::RealMoji = sqlx::query_as(
        "INSERT INTO realmojis (id, post_id, reactor_id, image_id, reaction_type, created_at) VALUES ('r6', 'n1', 'a', 'img-r6', 'like', now()) RETURNING id, post_id, reactor_id, image_id, reaction_type, created_at, replaced_at, deleted_at",
    )
    .fetch_one(&pool)
    .await?;
    state.record_realmoji(&reaction).await;
    let comment: crate::comment::Comment = sqlx::query_as(
        "INSERT INTO comments (id, post_id, author_id, body, created_at) VALUES ('c6', 'n1', 'a', 'mine', now()) RETURNING id, post_id, author_id, body, created_at, deleted_at",
    )
    .fetch_one(&pool)
    .await?;
    state.record_comment(&comment).await;
    assert_memories_match(&pool, &state, "a", d(2026, 11, 7), d(2026, 11, 8)).await?;
    // 初期化（reload）の後は作り直す
    sqlx::query("DELETE FROM comments WHERE id = 'c6'").execute(&pool).await?;
    sqlx::query("DELETE FROM realmojis WHERE id = 'r6'").execute(&pool).await?;
    sqlx::query("DELETE FROM posts WHERE id = 'n1'").execute(&pool).await?;
    state.reload().await;
    assert_all_memories_match(&pool, &state).await?;
    assert_memories_match(&pool, &state, "a", d(2026, 11, 7), d(2026, 11, 8)).await?;
    pool.close().await;
    Ok(())
}

// architect-cc 11（P-image-auth-mem）：画像の可否の索引が image_api の SQL と矛盾しないこと。
// 索引が「見える」と答えた画像は SQL でも見え、所有者と署名鍵が一致する。索引は見えない画像を答えない。
// ISUREAL_IMAGE_INDEX を有効にするので単独で実行する：
// STATE_TEST_DATABASE_URL=... cargo test --lib image_index_matches_sql -- --ignored --test-threads=1
const IMAGE_VISIBILITY_SQL: &str = r#"
   SELECT i.owner_user_id, u.secret_key_hash, COALESCE(
     u.profile_image_id = i.id
     OR EXISTS (
       SELECT 1 FROM posts p
       WHERE p.image_id = i.id AND p.author_id = u.id AND p.deleted_at IS NULL
     )
     OR EXISTS (
       SELECT 1 FROM realmojis r
       JOIN posts p ON p.id = r.post_id AND p.deleted_at IS NULL
       JOIN users author ON author.id = p.author_id AND author.status = 'active'
       WHERE r.image_id = i.id AND r.reactor_id = u.id AND r.replaced_at IS NULL AND r.deleted_at IS NULL
     ), false) AS visible
   FROM image_directory i JOIN users u ON u.id = i.owner_user_id
   WHERE i.id = $1 AND u.status = 'active'
"#;

fn image(n: u32) -> String {
    format!("00000000-0000-4000-8000-{n:012}")
}

/// 索引の答えを SQL と照合し、索引が「見える」と答えた画像を返す
async fn indexed_visible_images(pool: &PgPool, state: &OwnerState) -> Result<Vec<String>, Error> {
    let mut hits = Vec::new();
    for n in 1..=20 {
        let id = image(n);
        let sql: Option<(String, String, bool)> = sqlx::query_as(IMAGE_VISIBILITY_SQL)
            .bind(&id)
            .fetch_optional(pool)
            .await?;
        if let Some(authorization) = state.indexed_image(&id) {
            let (owner, secret, visible) = sql.unwrap_or_else(|| panic!("{id}: indexed but no SQL row"));
            assert!(visible, "{id}: indexed as visible but SQL says invisible");
            assert_eq!(authorization.owner_user_id, owner, "{id}");
            assert_eq!(authorization.secret_key_hash, secret, "{id}");
            assert_eq!(authorization.media_type, "image/jpeg");
            hits.push(id);
        }
    }
    Ok(hits)
}

#[tokio::test]
#[ignore = "requires STATE_TEST_DATABASE_URL; run alone because it enables ISUREAL_IMAGE_INDEX"]
async fn image_index_matches_sql() -> Result<(), Error> {
    // SAFETY: run alone (see above); the flag is read once by a LazyLock.
    unsafe { std::env::set_var("ISUREAL_IMAGE_INDEX", "1") };
    let pool = schema_pool().await?;
    let post = |n: u32| format!("00000000-0000-4000-9000-{n:012}");
    let realmoji = |n: u32| format!("00000000-0000-4000-a000-{n:012}");
    // 画像の所有者：1,2,8,10 は a、3,4,5,9,11,12 は b、6 は gone、7 は a（b の投稿への反応）。8 は所有者と投稿者が違う
    for (n, owner) in [(1, "a"), (2, "a"), (3, "b"), (4, "b"), (5, "b"), (6, "gone"), (7, "a"), (8, "b"),
                       (9, "b"), (10, "a"), (11, "b"), (12, "b")] {
        sqlx::query("INSERT INTO image_objects(id, owner_user_id, data, media_type, created_at) VALUES ($1, $2, '\\xffd8'::bytea, 'image/jpeg', '2026-10-31 03:00Z')")
            .bind(image(n)).bind(owner).execute(&pool).await?;
    }
    sqlx::raw_sql("INSERT INTO posting_windows (id, region, local_date, starts_at, on_time_deadline, ended_at) VALUES ('w-1031', 'asia', '2026-10-31', '2026-10-31 03:00Z', '2026-10-31 03:02Z', '2026-10-31 04:00Z')")
        .execute(&pool).await?;
    for (p, author, img, deleted) in [(1, "a", 1, false), (2, "a", 2, false), (3, "b", 3, false), (4, "a", 8, false)] {
        sqlx::query("INSERT INTO posts (id, author_id, posting_window_id, image_id, visibility, location_kind, posted_at, deleted_at) VALUES ($1, $2, 'w-1031', $3, 'public', 'none', '2026-10-31 03:01Z', CASE WHEN $4 THEN now() END)")
            .bind(post(p)).bind(author).bind(image(img)).bind(deleted).execute(&pool).await?;
    }
    for (r, p, reactor, img, replaced) in [(1, 1, "b", 4, false), (0, 1, "b", 5, true), (2, 1, "gone", 6, false), (3, 3, "a", 7, false)] {
        sqlx::query("INSERT INTO realmojis (id, post_id, reactor_id, image_id, reaction_type, created_at, replaced_at) VALUES ($1, $2, $3, $4, 'like', '2026-10-31 03:10Z', CASE WHEN $5 THEN now() END)")
            .bind(realmoji(r)).bind(post(p)).bind(reactor).bind(image(img)).bind(replaced).execute(&pool).await?;
    }
    let state = OwnerState::load(pool.clone()).await?;
    // 準備中は答えない（SQL に任せる）
    assert!(indexed_visible_images(&pool, &state).await?.is_empty());
    state.image_index_build_now().await?;
    // 1・2・3（投稿）と 4・7（現在の RealMoji）。5 は差し替え済み、6 は反応した人が退会、8 は所有者が投稿者と違う
    assert_eq!(indexed_visible_images(&pool, &state).await?, [1, 2, 3, 4, 7].map(image));

    // 過去の投稿の削除（after_post_write と同じ位置で取り消す）
    sqlx::query("UPDATE posts SET deleted_at = now() WHERE id = $1").bind(post(2)).execute(&pool).await?;
    state.image_index_revoke_post(&post(2));
    assert_eq!(indexed_visible_images(&pool, &state).await?, [1, 3, 4, 7].map(image));
    // 過去の投稿の RealMoji の差し替え（Inner に無い投稿：refresh_engagement の経路）
    sqlx::query("UPDATE realmojis SET replaced_at = now() WHERE id = $1").bind(realmoji(1)).execute(&pool).await?;
    sqlx::query("INSERT INTO realmojis (id, post_id, reactor_id, image_id, reaction_type, created_at) VALUES ($1, $2, 'b', $3, 'smile', now())")
        .bind(realmoji(9)).bind(post(1)).bind(image(9)).execute(&pool).await?;
    state.refresh_engagement(&post(1)).await;
    assert_eq!(indexed_visible_images(&pool, &state).await?, [1, 3, 7].map(image));

    // 有効な期間の新しい投稿（record_created_post）と RealMoji の作成・差し替え・遅れた通知（record_realmoji）
    sqlx::query("INSERT INTO image_objects(id, owner_user_id, data, media_type) VALUES ($1, 'a', '\\xffd8'::bytea, 'image/jpeg')")
        .bind(image(13)).execute(&pool).await?;
    sqlx::query("INSERT INTO posts (id, author_id, posting_window_id, image_id, visibility, location_kind, posted_at) VALUES ($1, 'a', 'w-asia', $2, 'public', 'none', now())")
        .bind(post(10)).bind(image(10)).execute(&pool).await?;
    let created = crate::post::get_post(&pool, &post(10)).await?;
    state.record_created_post(&created).await;
    assert_eq!(indexed_visible_images(&pool, &state).await?, [1, 3, 7, 10].map(image));
    let insert_realmoji = |r: u32, img: u32| {
        let pool = pool.clone();
        async move {
            let reaction: crate::realmoji::RealMoji = sqlx::query_as(
                "INSERT INTO realmojis (id, post_id, reactor_id, image_id, reaction_type, created_at) VALUES ($1, $2, 'b', $3, 'like', clock_timestamp()) RETURNING id, post_id, reactor_id, image_id, reaction_type, created_at, replaced_at, deleted_at",
            )
            .bind(realmoji(r)).bind(post(10)).bind(image(img))
            .fetch_one(&pool)
            .await?;
            Ok::<_, Error>(reaction)
        }
    };
    let first = insert_realmoji(11, 11).await?;
    state.record_realmoji(&first).await;
    assert_eq!(indexed_visible_images(&pool, &state).await?, [1, 3, 7, 10, 11].map(image));
    sqlx::query("UPDATE realmojis SET replaced_at = now() WHERE id = $1").bind(realmoji(11)).execute(&pool).await?;
    let second = insert_realmoji(12, 12).await?;
    state.record_realmoji(&second).await;
    assert_eq!(indexed_visible_images(&pool, &state).await?, [1, 3, 7, 10, 12].map(image));
    // 遅れて届いた古い通知は新しいものを戻さず、その投稿の RealMoji を索引から外す（SQL に任せる）
    state.record_realmoji(&first).await;
    assert_eq!(indexed_visible_images(&pool, &state).await?, [1, 3, 7, 10].map(image));

    // 退会（応答の時に Inner.users で判定）：b の投稿の画像と b の RealMoji の画像
    sqlx::query("UPDATE users SET status = 'deleted', deleted_at = now() WHERE id = 'b'").execute(&pool).await?;
    state.refresh_user("b").await;
    assert_eq!(indexed_visible_images(&pool, &state).await?, [1, 10].map(image));
    // プロフィール画像は索引に入れない（Inner の visible_profile_image と SQL のまま）
    sqlx::query("UPDATE users SET profile_image_id = $1 WHERE id = 'a'").bind(image(13)).execute(&pool).await?;
    state.refresh_user("a").await;
    assert!(state.indexed_image(&image(13)).is_none());

    // 初期化（reload）：捨てて作り直すまでは答えない。作り直した後は SQL で見える投稿・RealMoji の画像を全部答える
    state.reload().await;
    assert!(indexed_visible_images(&pool, &state).await?.is_empty());
    state.image_index_build_now().await?;
    assert_eq!(indexed_visible_images(&pool, &state).await?, [1, 10].map(image));
    pool.close().await;
    Ok(())
}
