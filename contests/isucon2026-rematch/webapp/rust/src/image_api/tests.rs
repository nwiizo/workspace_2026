use super::*;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use crate::config::Config;
use sqlx::postgres::PgPoolOptions;

#[tokio::test]
#[ignore = "run alone: STATE_TEST_DATABASE_URL, private ISUREAL_IMAGE_CACHE_DIR, and synthetic blob HTTP"]
async fn external_read_cache_preserves_body_and_authorization() -> anyhow::Result<()> {
    use axum::body::{Body, to_bytes};
    use axum::extract::Path;
    use axum::http::HeaderMap;
    use bytes::Bytes;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const KEY: &str = "external-cache-synthetic-key-0123456789";
    let cache_dir = std::path::PathBuf::from(std::env::var("ISUREAL_IMAGE_CACHE_DIR")?);
    let enabled = std::env::var("ISUREAL_IMAGE_CACHE_EXTERNAL_READ_LRU").as_deref() == Ok("1");
    let ids: Vec<String> = (0..3).map(|_| uuid::Uuid::new_v4().to_string()).collect();
    // Two bodies exceed the test's 1 MiB LRU; the third is an ordinary PG body.
    let bodies = Arc::new(HashMap::from([
        (ids[0].clone(), Bytes::from(vec![11; 600 * 1024])),
        (ids[1].clone(), Bytes::from(vec![22; 600 * 1024])),
    ]));
    let shipped = Arc::new(AtomicBool::new(false));
    let primary_reads = Arc::new(AtomicUsize::new(0));
    let edge_reads = Arc::new(AtomicUsize::new(0));
    let mut tasks = Vec::new();
    let mut origins = Vec::new();
    for primary in [true, false] {
        let bodies = bodies.clone();
        let shipped = shipped.clone();
        let reads = if primary {
            primary_reads.clone()
        } else {
            edge_reads.clone()
        };
        let router = axum::Router::new().route(
            "/_internal/blobs/{id}",
            axum::routing::get(move |Path(id): Path<String>, headers: HeaderMap| {
                let bodies = bodies.clone();
                let shipped = shipped.clone();
                let reads = reads.clone();
                async move {
                    assert_eq!(headers["x-isureal-blob-key"], KEY);
                    reads.fetch_add(1, Ordering::SeqCst);
                    if primary && !shipped.load(Ordering::SeqCst) {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    match bodies.get(&id) {
                        Some(data) => Response::new(Body::from(data.clone())),
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        origins.push(format!("http://{}", listener.local_addr()?));
        tasks.push(tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap()
        }));
    }
    // SAFETY: ignored test, explicitly run alone with process-global caches unused.
    unsafe {
        std::env::set_var("ISUREAL_IMAGE_ACCEL", "0");
        std::env::set_var("ISUREAL_IMAGE_CACHE_EXTERNAL", "0");
        std::env::set_var("ISUREAL_IMAGE_CACHE_MIN_FREE_BYTES", "0");
        std::env::set_var("ISUREAL_RECENT_BODY_MB", "1");
        std::env::set_var("ISUREAL_BLOB_URL", &origins[0]);
        std::env::set_var("ISUREAL_BLOB_KEY", KEY);
        std::env::set_var("ISUREAL_EDGE_BODY_ORIGINS", &origins[1]);
    }
    let url = std::env::var("STATE_TEST_DATABASE_URL")?;
    let schema = format!("external_read_test_{}", uuid::Uuid::new_v4().simple());
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await?;
    let search_schema = schema.clone();
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .after_connect(move |connection, _| {
            let sql = format!("SET search_path TO {search_schema}, public");
            Box::pin(async move {
                sqlx::query(&sql).execute(connection).await?;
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
    sqlx::raw_sql("INSERT INTO users(id,username,secret_key_hash,display_name,region) VALUES('author','author',repeat('11',32),'Author','asia'); INSERT INTO posting_windows(id,region,local_date,starts_at,on_time_deadline,ended_at) VALUES('past','asia','2026-11-06',now()-interval '1 day',now()-interval '1 day',now()-interval '1 hour');")
        .execute(&pool).await?;
    for (index, id) in ids.iter().enumerate() {
        sqlx::query("INSERT INTO image_objects(id,owner_user_id,data,media_type,blob_external) VALUES($1,'author',$2,'image/jpeg',$3)")
            .bind(id).bind(if index < 2 { b"".as_slice() } else { b"initial-body".as_slice() })
            .bind(index < 2).execute(&pool).await?;
        sqlx::query("INSERT INTO posts(id,author_id,posting_window_id,image_id,visibility,location_kind,posted_at) VALUES($1,'author','past',$2,'public','none',now())")
            .bind(format!("post-{index}")).bind(id).execute(&pool).await?;
    }
    let h = HandlerContext {
        db: pool.clone(),
        config: Config {
            region: "asia".into(),
            db_host: "unused".into(),
            db_port: "0".into(),
            db_user: "synthetic".into(),
            db_password: String::new(),
            db_name: "synthetic".into(),
            log_level: "error".into(),
        },
        ip_bans: Default::default(),
        window_version: tokio::sync::watch::channel(0).1,
    };
    async fn read(h: &HandlerContext, id: &str, expires: i64, key: u8) -> (StatusCode, Bytes) {
        let sig = URL_SAFE_NO_PAD.encode(crate::image_signature::image_signature(
            &[key; 32], id, expires,
        ));
        let exp = expires.to_string();
        let response = get_image(
            h,
            format!("exp={exp}&sig={sig}"),
            Ok(Bind(GetImageRequest {
                image_id: id.into(),
                exp,
                sig,
            })),
        )
        .await
        .into_response();
        (
            response.status(),
            to_bytes(response.into_body(), 2 * 1024 * 1024)
                .await
                .unwrap(),
        )
    }
    let expires = Utc::now().timestamp() + 3600;
    let first = read(&h, &ids[0], expires, 0x11).await;
    assert_eq!(first, (StatusCode::OK, bodies[&ids[0]].clone()));
    assert_eq!(edge_reads.load(Ordering::SeqCst), 1);
    assert_eq!(
        cache_dir.join(&ids[0]).exists(),
        !enabled,
        "external GET unexpectedly wrote a disk copy"
    );
    assert_eq!(image_cache::recent(&ids[0]).is_some(), enabled);
    let reads = primary_reads.load(Ordering::SeqCst);
    assert_eq!(read(&h, &ids[0], expires, 0x11).await, first);
    assert_eq!(
        primary_reads.load(Ordering::SeqCst),
        reads,
        "warm read fetched primary again"
    );
    assert_eq!(
        edge_reads.load(Ordering::SeqCst),
        1,
        "warm read fetched edge again"
    );
    assert_eq!(
        read(&h, &ids[0], Utc::now().timestamp() - 1, 0x11).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        read(&h, &ids[0], expires, 0x22).await.0,
        StatusCode::FORBIDDEN
    );
    sqlx::query("UPDATE posts SET deleted_at=now() WHERE id='post-0'")
        .execute(&pool)
        .await?;
    assert_eq!(
        read(&h, &ids[0], expires, 0x11).await.0,
        StatusCode::FORBIDDEN
    );
    sqlx::query("UPDATE posts SET deleted_at=NULL WHERE id='post-0'")
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE users SET secret_key_hash=repeat('22',32) WHERE id='author'")
        .execute(&pool)
        .await?;
    assert_eq!(
        read(&h, &ids[0], expires, 0x11).await.0,
        StatusCode::FORBIDDEN
    );
    assert_eq!(read(&h, &ids[0], expires, 0x22).await, first);
    sqlx::query("UPDATE users SET secret_key_hash=repeat('11',32) WHERE id='author'")
        .execute(&pool)
        .await?;
    sqlx::query("UPDATE users SET status='deleted' WHERE id='author'")
        .execute(&pool)
        .await?;
    assert_eq!(
        read(&h, &ids[0], expires, 0x11).await.0,
        StatusCode::FORBIDDEN
    );
    sqlx::query("UPDATE users SET status='active' WHERE id='author'")
        .execute(&pool)
        .await?;
    let second = read(&h, &ids[1], expires, 0x11).await;
    assert_eq!(second, (StatusCode::OK, bodies[&ids[1]].clone()));
    if enabled {
        assert!(
            image_cache::recent(&ids[0]).is_none(),
            "LRU did not evict over-capacity body"
        );
        assert_eq!(image_cache::recent_census(), (1, 600 * 1024));
    }
    shipped.store(true, Ordering::SeqCst);
    let edge_before = edge_reads.load(Ordering::SeqCst);
    assert_eq!(read(&h, &ids[0], expires, 0x11).await, first);
    assert_eq!(
        edge_reads.load(Ordering::SeqCst),
        edge_before,
        "shipped body still used edge"
    );
    assert_eq!(
        read(&h, &ids[2], expires, 0x11).await,
        (StatusCode::OK, Bytes::from_static(b"initial-body"))
    );
    assert_eq!(std::fs::read(cache_dir.join(&ids[2]))?, b"initial-body");
    // All process-local body/id caches are empty after initialize/restart. The
    // durable reference still selects primary storage without relying on them.
    image_cache::purge_uploaded().await;
    assert!(image_cache::recent(&ids[0]).is_none());
    assert!(!image_cache::uploaded_externally(&ids[0]));
    let primary_before = primary_reads.load(Ordering::SeqCst);
    assert_eq!(read(&h, &ids[0], expires, 0x11).await, first);
    if enabled {
        assert_eq!(primary_reads.load(Ordering::SeqCst), primary_before + 1);
    }
    sqlx::query("DELETE FROM posts WHERE id='post-0'")
        .execute(&pool)
        .await?;
    sqlx::query("DELETE FROM image_objects WHERE id=$1")
        .bind(&ids[0])
        .execute(&pool)
        .await?;
    assert_eq!(
        read(&h, &ids[0], expires, 0x11).await.0,
        StatusCode::FORBIDDEN
    );
    for task in tasks {
        task.abort();
    }
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await?;
    admin.close().await;
    Ok(())
}

async fn image(h: &Arc<HandlerContext>, id: &str, byte: u8, status: StatusCode) {
    image_with_media(h, id, byte, status, "image/jpeg").await;
}

async fn image_with_media(
    h: &Arc<HandlerContext>,
    id: &str,
    byte: u8,
    status: StatusCode,
    media_type: &str,
) {
    let exp = (Utc::now().timestamp() + 3600).to_string();
    let sig = URL_SAFE_NO_PAD.encode(crate::image_signature::image_signature(
        &[byte; 32],
        id,
        exp.parse().unwrap(),
    ));
    let response = get_image_handler(
        State(h.clone()),
        RawQuery(Some(format!("exp={exp}&sig={sig}"))),
        Ok(Bind(GetImageRequest {
            image_id: id.into(),
            exp,
            sig,
        })),
    )
    .await;
    assert_eq!(response.status(), status, "image {id}");
    assert_eq!(response.headers()[header::CACHE_CONTROL], "no-store");
    if status == StatusCode::OK {
        assert_eq!(response.headers()[header::CONTENT_TYPE], media_type);
    }
}

async fn authorization_queries(pool: &sqlx::PgPool) -> i64 {
    sqlx::query_scalar("SELECT COALESCE(sum(calls), 0)::bigint FROM public.pg_stat_statements WHERE (query LIKE '%FROM image_objects i JOIN users u%' OR query LIKE '%FROM image_directory i JOIN users u%') AND query NOT LIKE '%pg_stat_statements%'")
        .fetch_one(pool).await.unwrap()
}

// OWNER is process-global: run this test alone. All accounts and the schema are
// synthetic, and the body cache must be pointed at a private temporary directory.
#[tokio::test]
#[ignore = "requires STATE_TEST_DATABASE_URL and an isolated ISUREAL_IMAGE_CACHE_DIR; run alone"]
async fn authorization_cache_preserves_revocation_and_avoids_metadata_sql() -> Result<(), Error> {
    let url = std::env::var("STATE_TEST_DATABASE_URL").map_err(anyhow::Error::from)?;
    assert!(std::env::var_os("ISUREAL_IMAGE_CACHE_DIR").is_some());
    let schema = format!("image_auth_test_{}", uuid::Uuid::new_v4().simple());
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await?;
    let search_schema = schema.clone();
    let pool = PgPoolOptions::new()
        .max_connections(3)
        .after_connect(move |connection, _| {
            let sql = format!("SET search_path TO {search_schema}, public");
            Box::pin(async move {
                sqlx::query(&sql).execute(connection).await?;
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
    sqlx::raw_sql(r#"
        INSERT INTO users (id, username, secret_key_hash, display_name, region) VALUES
          ('author','author',repeat('11',32),'Author','asia'),
          ('reactor','reactor',repeat('22',32),'Reactor','asia');
        INSERT INTO posting_windows (id,region,local_date,starts_at,on_time_deadline,ended_at)
          VALUES ('past','asia','2026-11-06',now()-interval '1 day',now()-interval '1 day',now()-interval '1 hour');
    "#).execute(&pool).await?;
    let images: Vec<String> = (0..5).map(|_| uuid::Uuid::new_v4().to_string()).collect();
    for (index, id) in images.iter().enumerate() {
        sqlx::query("INSERT INTO image_objects(id,owner_user_id,data,media_type) VALUES($1,$2,$3,'image/jpeg')")
            .bind(id).bind(if index == 1 || index == 4 { "reactor" } else { "author" })
            .bind(include_bytes!("../state/tiny.jpg").as_slice()).execute(&pool).await?;
    }
    sqlx::query("INSERT INTO posts(id,author_id,posting_window_id,image_id,visibility,location_kind,posted_at) VALUES('post','author','past',$1,'public','none',now())")
        .bind(&images[0]).execute(&pool).await?;
    sqlx::query("INSERT INTO realmojis(id,post_id,reactor_id,image_id,reaction_type,created_at) VALUES('reaction','post','reactor',$1,'smile',now())")
        .bind(&images[1]).execute(&pool).await?;
    sqlx::query("UPDATE users SET profile_image_id=$1 WHERE id='author'")
        .bind(&images[2])
        .execute(&pool)
        .await?;
    let state = crate::state::enable(&pool).await?;
    let h = Arc::new(HandlerContext {
        db: pool.clone(),
        config: Config {
            region: "asia".into(),
            db_host: "unused".into(),
            db_port: "0".into(),
            db_user: "synthetic".into(),
            db_password: String::new(),
            db_name: "synthetic".into(),
            log_level: "error".into(),
        },
        ip_bans: Default::default(),
        window_version: tokio::sync::watch::channel(0).1,
    });
    assert!(
        state.visible_post_image(&images[0]).is_none(),
        "past images must exercise SQL"
    );
    let before = authorization_queries(&pool).await;
    image(&h, &images[0], 0x11, StatusCode::OK).await;
    assert!(state.image_authorization(&images[0]).1.is_some());
    let cold = authorization_queries(&pool).await;
    assert_eq!(cold - before, 1, "cold path must decode SQL metadata");
    image(&h, &images[0], 0x11, StatusCode::OK).await;
    assert_eq!(
        authorization_queries(&pool).await,
        cold,
        "warm path must skip metadata SQL"
    );
    // Post deletion also revokes the reactor-owned image.
    image(&h, &images[1], 0x22, StatusCode::OK).await;
    sqlx::query("UPDATE posts SET deleted_at=now() WHERE id='post'")
        .execute(&pool)
        .await?;
    crate::state::sync::after_post_deleted("author", "post").await;
    image(&h, &images[0], 0x11, StatusCode::FORBIDDEN).await;
    image(&h, &images[1], 0x22, StatusCode::FORBIDDEN).await;
    assert!(state.image_authorization(&images[0]).1.is_none());
    sqlx::query("UPDATE posts SET deleted_at=NULL, visibility='friends' WHERE id='post'")
        .execute(&pool)
        .await?;
    crate::state::sync::after_post_write("author", "post").await;
    image(&h, &images[0], 0x11, StatusCode::OK).await;
    image(&h, &images[1], 0x22, StatusCode::OK).await;
    // Replacement and deletion use both engagement hooks.
    sqlx::query("UPDATE realmojis SET replaced_at=now() WHERE id='reaction'")
        .execute(&pool)
        .await?;
    state.refresh_engagement("post").await;
    image(&h, &images[1], 0x22, StatusCode::FORBIDDEN).await;
    sqlx::query("UPDATE realmojis SET image_id=$1,replaced_at=NULL WHERE id='reaction'")
        .bind(&images[4])
        .execute(&pool)
        .await?;
    state.refresh_engagement("post").await;
    image(&h, &images[4], 0x22, StatusCode::OK).await;
    sqlx::query("UPDATE realmojis SET deleted_at=now() WHERE id='reaction'")
        .execute(&pool)
        .await?;
    state.refresh_engagement_of("realmojis", "reaction").await;
    image(&h, &images[4], 0x22, StatusCode::FORBIDDEN).await;
    sqlx::query("UPDATE realmojis SET deleted_at=NULL WHERE id='reaction'")
        .execute(&pool)
        .await?;
    state.refresh_engagement("post").await;
    image(&h, &images[4], 0x22, StatusCode::OK).await;
    // The author and image owner differ for RealMoji: either withdrawal revokes it.
    for user in ["author", "reactor"] {
        sqlx::query("UPDATE users SET status='deleted' WHERE id=$1")
            .bind(user)
            .execute(&pool)
            .await?;
        crate::state::sync::after_user_write(user).await;
        image(&h, &images[4], 0x22, StatusCode::FORBIDDEN).await;
        sqlx::query("UPDATE users SET status='active' WHERE id=$1")
            .bind(user)
            .execute(&pool)
            .await?;
        crate::state::sync::after_user_write(user).await;
        image(&h, &images[4], 0x22, StatusCode::OK).await;
    }
    // SQL metadata allows media other than JPEG; a cached hit must preserve it.
    sqlx::query("UPDATE image_objects SET media_type='image/png' WHERE id=$1")
        .bind(&images[4])
        .execute(&pool)
        .await?;
    state.refresh_engagement("post").await;
    image_with_media(&h, &images[4], 0x22, StatusCode::OK, "image/png").await;
    image_with_media(&h, &images[4], 0x22, StatusCode::OK, "image/png").await;
    image(&h, &images[2], 0x11, StatusCode::OK).await;
    sqlx::query("UPDATE users SET profile_image_id=$1 WHERE id='author'")
        .bind(&images[3])
        .execute(&pool)
        .await?;
    crate::state::sync::after_user_write("author").await;
    image(&h, &images[2], 0x11, StatusCode::FORBIDDEN).await;
    image(&h, &images[3], 0x11, StatusCode::OK).await;
    image(&h, &images[0], 0x11, StatusCode::OK).await;
    let generation = state.image_authorization(&images[0]).0;
    crate::state::sync::after_initialize().await;
    let (new_generation, entry) = state.image_authorization(&images[0]);
    assert_ne!(new_generation, generation);
    assert!(entry.is_none());
    // A failed owner refresh falls back to SQL; recovery does not retain cache.
    sqlx::query("UPDATE users SET secret_key_hash='invalid' WHERE id='author'")
        .execute(&pool)
        .await?;
    crate::state::sync::after_user_write("author").await;
    assert!(crate::state::owner().is_none());
    sqlx::query("UPDATE users SET secret_key_hash=repeat('11',32) WHERE id='author'")
        .execute(&pool)
        .await?;
    let before = authorization_queries(&pool).await;
    image(&h, &images[0], 0x11, StatusCode::OK).await;
    assert_eq!(authorization_queries(&pool).await - before, 1);
    crate::state::sync::after_initialize().await;
    assert!(crate::state::owner().is_some());
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await?;
    admin.close().await;
    Ok(())
}
