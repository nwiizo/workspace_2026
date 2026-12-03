// ccarch-N7：投稿期間の開始が、進行中の利用者の書き込みを待たずに終わり、通知の対象は開始時点の地域のアクティブ利用者のままであること。
// 開始専用のプールはプロセス共通なので単独で実行する：N7_DATABASE_URL=… cargo test --lib open_does_not_wait -- --ignored
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::http::Request;
use sha2::{Digest, Sha256};
use sqlx::postgres::PgPoolOptions;
use tower::ServiceExt;

use crate::api_error::Error;
use crate::config::Config;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires N7_DATABASE_URL; run alone because the admin pool is process-wide"]
async fn open_does_not_wait_for_user_writes_and_keeps_targets() -> Result<(), Error> {
    let url = std::env::var("N7_DATABASE_URL").map_err(anyhow::Error::from)?;
    let name = format!("n7_{}", uuid::Uuid::new_v4().simple());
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
    sqlx::raw_sql(
        &include_str!("../../../sql/002-indexes.sql")
            .replace("PERFORM pg_prewarm", "-- PERFORM pg_prewarm"),
    )
    .execute(&pool)
    .await?;
    sqlx::query(
        "INSERT INTO administrators (id, username, password_hash) VALUES ('admin', 'admin', $1)",
    )
    .bind(hex::encode(Sha256::digest(b"pw")))
    .execute(&pool)
    .await?;
    sqlx::query(
        r#"INSERT INTO users (id, username, secret_key_hash, display_name, region, status)
           SELECT r || '-' || n, r || '-' || n, repeat('00', 32), r || n, r, CASE WHEN n % 50 = 0 THEN 'deleted' ELSE 'active' END
           FROM unnest(ARRAY['asia', 'europe']) AS r, generate_series(1, 2000) AS n"#,
    )
    .execute(&pool)
    .await?;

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
    let send = |method: &str, path: &str, token: Option<&str>, body: serde_json::Value| {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("content-type", "application/json");
        if let Some(token) = token {
            request = request.header("authorization", format!("Bearer {token}"));
        }
        let request = request.body(Body::from(body.to_string())).unwrap();
        let app = app.clone();
        async move {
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
        None,
        serde_json::json!({"username": "admin", "password": "pw"}),
    )
    .await;
    let token = login["token"].as_str().unwrap().to_owned();

    // 別のトランザクションが users を書き換えたまま（コミットしない）：プロフィール更新と登録
    let mut held = pool.begin().await?;
    sqlx::query("UPDATE users SET bio = 'held' WHERE id = 'asia-1'")
        .execute(&mut *held)
        .await?;
    sqlx::query("INSERT INTO users (id, username, secret_key_hash, display_name, region) VALUES ('late', 'late', repeat('00', 32), 'late', 'asia')")
        .execute(&mut *held)
        .await?;

    let started = Instant::now();
    let (status, opened) = tokio::time::timeout(
        Duration::from_secs(3),
        send(
            "POST",
            "/api/admin/posting-window",
            Some(&token),
            serde_json::json!({"region": "asia", "localDate": "2026-11-08", "onTimeSeconds": 30}),
        ),
    )
    .await
    .expect("open must not wait for the held users transaction");
    let elapsed = started.elapsed();
    assert_eq!(status, 201, "{opened}");
    eprintln!("open with a held users write: {elapsed:?}");
    assert!(elapsed < Duration::from_millis(1000), "{elapsed:?}");
    held.commit().await?;

    // 対象は開始時点の asia のアクティブ利用者（退会済み・europe・コミット前の登録は含まない）
    let window_id = opened["id"].as_str().unwrap().to_owned();
    let (count, missing, extra): (i64, i64, i64) = sqlx::query_as(
        r#"SELECT
             (SELECT count(*) FROM notifications WHERE posting_window_id = $1),
             (SELECT count(*) FROM users u WHERE u.region = 'asia' AND u.status = 'active' AND u.id <> 'late'
                AND NOT EXISTS (SELECT 1 FROM notifications n WHERE n.posting_window_id = $1 AND n.user_id = u.id)),
             (SELECT count(*) FROM notifications n JOIN users u ON u.id = n.user_id
                WHERE n.posting_window_id = $1 AND (u.region <> 'asia' OR u.status <> 'active' OR u.id = 'late'))"#,
    )
    .bind(&window_id)
    .fetch_one(&pool)
    .await?;
    assert_eq!((count, missing, extra), (1960, 0, 0));

    // 同じ地域の同日の再開始は 409、別地域は並行して開始できる
    let (status, _) = send(
        "POST",
        "/api/admin/posting-window",
        Some(&token),
        serde_json::json!({"region": "asia", "localDate": "2026-11-08"}),
    )
    .await;
    assert_eq!(status, 409);
    let (a, b) = tokio::join!(
        send(
            "POST",
            "/api/admin/posting-window",
            Some(&token),
            serde_json::json!({"region": "asia", "localDate": "2026-11-09"})
        ),
        send(
            "POST",
            "/api/admin/posting-window",
            Some(&token),
            serde_json::json!({"region": "asia", "localDate": "2026-11-09"})
        ),
    );
    let mut statuses = [a.0, b.0];
    statuses.sort();
    assert_eq!(statuses, [201, 409]);
    let active: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM posting_windows WHERE region = 'asia' AND ended_at IS NULL",
    )
    .fetch_one(&pool)
    .await?;
    assert_eq!(active, 1);
    let (status, _) = send(
        "POST",
        "/api/admin/posting-window",
        Some(&token),
        serde_json::json!({"region": "europe", "localDate": "2026-11-08"}),
    )
    .await;
    assert_eq!(status, 201);
    Ok(())
}
