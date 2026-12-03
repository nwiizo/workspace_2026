use super::*;
use axum::http::HeaderMap;
use std::collections::HashMap;
use tower::ServiceExt;

const KEY: &str = "local-test-key-only-0123456789abcdef";

struct Directory(PathBuf);
impl Directory {
    fn new() -> Self {
        Self(std::env::temp_dir().join(format!("isureal-blob-{}", Uuid::new_v4())))
    }
}
impl Drop for Directory {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

// E505：HEAD を省くのは、PUT の前に GC が動いておらず、共有ロックまでに新しい GC も始まっていないときだけ
#[test]
fn gc_witness_skips_head_only_without_a_gc_since_the_put() {
    let witness = GcWitness::before_put();
    assert!(witness.untouched());
    GC_STARTS.fetch_add(1, Ordering::SeqCst);
    assert!(!witness.untouched(), "a GC started after the PUT began");
    GC_IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
    let during = GcWitness::before_put();
    assert!(!during.untouched(), "a GC is in flight");
    GC_IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
    assert!(!during.untouched(), "the PUT overlapped a GC");
    assert!(GcWitness::before_put().untouched());
}

#[test]
fn durable_body_is_immutable_idempotent_and_survives_reopen() {
    let directory = Directory::new();
    let id = Uuid::new_v4().to_string();
    store_durable(&directory.0, &id, b"body-one").unwrap();
    store_durable(&directory.0, &id, b"body-one").unwrap();
    assert!(store_durable(&directory.0, &id, b"body-two").is_err());
    assert_eq!(fs::read(directory.0.join(&id)).unwrap(), b"body-one");
    assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 1);
    assert!(store_durable(&directory.0, "../outside", b"bad").is_err());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&directory.0).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::metadata(directory.0.join(id))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }
}

#[test]
fn gc_only_removes_unreferenced_objects_and_own_temporary_files() {
    let directory = Directory::new();
    let live = Uuid::new_v4().to_string();
    let orphan = Uuid::new_v4().to_string();
    store_durable(&directory.0, &live, b"live").unwrap();
    store_durable(&directory.0, &orphan, b"orphan").unwrap();
    fs::write(
        directory.0.join(format!(".upload-{}.tmp", Uuid::new_v4())),
        b"partial",
    )
    .unwrap();
    fs::write(directory.0.join("operator-note"), b"keep").unwrap();
    assert_eq!(
        collect_files(&directory.0, &HashSet::from([live.clone()])).unwrap(),
        2
    );
    assert_eq!(fs::read(directory.0.join(live)).unwrap(), b"live");
    assert!(directory.0.join("operator-note").exists());
}

fn service(directory: &Path, dsn: String) -> Arc<BlobService> {
    Arc::new(BlobService {
        directory: directory.to_owned(),
        key: KEY.into(),
        dsn,
        append: None,
        append_write: false,
        gc: ServiceGc::default(),
    })
}

#[tokio::test]
#[ignore = "run alone: opens a real synthetic pack through the blob HTTP router"]
async fn pack_service_returns_exact_bodies_and_bounds_real_batches() -> anyhow::Result<()> {
    let directory = Directory::new();
    fs::create_dir_all(&directory.0)?;
    let path = directory.0.join("images.pack");
    fs::write(&path, b"firstsecond")?;
    let ids: Vec<_> = (0..3).map(|_| Uuid::new_v4().to_string()).collect();
    let large = PACK_BATCH_MAX_BYTES + 1;
    File::options().write(true).open(&path)?.set_len(11 + large)?;
    let index = crate::image_pack::Index::build(vec![
        (crate::image_pack::canonical_uuid(&ids[0]).unwrap(), 0, 5),
        (crate::image_pack::canonical_uuid(&ids[1]).unwrap(), 5, 6),
        (crate::image_pack::canonical_uuid(&ids[2]).unwrap(), 11, large as u32),
    ], 11 + large)?;
    fs::write(crate::image_pack::index_path(&path), index.encode())?;
    // SAFETY: explicitly isolated test; no configured pack has been accessed.
    unsafe { std::env::set_var("ISUREAL_IMAGE_PACK", &path); }
    let (client, task) = start(service(&directory.0, String::new())).await;
    let got = client.request("GET", &format!("/_internal/image-pack/{}", ids[1]), Bytes::new()).await?;
    assert_eq!(got, b"second");
    let missing = Uuid::new_v4().to_string();
    let input = [&ids[1], &missing, &ids[0], &ids[1]];
    let batch = client.request("POST", "/_internal/image-pack/batch",
        Bytes::from(serde_json::to_vec(&input)?)).await?;
    let expected = encode_pack_batch(&[
        Some(Bytes::from_static(b"second")), None,
        Some(Bytes::from_static(b"first")), Some(Bytes::from_static(b"second")),
    ]);
    assert_eq!(batch, expected);
    let oversized = client.request("POST", "/_internal/image-pack/batch",
        Bytes::from(serde_json::to_vec(&[&ids[2]])?)).await;
    assert!(oversized.unwrap_err().to_string().contains("413"));
    task.abort();
    Ok(())
}
// blobs.dat への追記方式（既定）。起動のたびに開き直して走査する
fn append_service(directory: &Path, dsn: String) -> Arc<BlobService> {
    Arc::new(BlobService {
        directory: directory.to_owned(),
        key: KEY.into(),
        dsn,
        append: Some(append::AppendStore::open(directory, MAX_BODY).unwrap()),
        append_write: true,
        gc: ServiceGc::default(),
    })
}
fn router(service: Arc<BlobService>) -> Router {
    service_router(service)
}
async fn start(service: Arc<BlobService>) -> (BlobClient, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        axum::serve(listener, router(service)).await.unwrap();
    });
    (BlobClient::new(origin, KEY, true).unwrap(), task)
}

#[tokio::test]
async fn gc_nonce_is_private_and_changes_when_the_blob_service_restarts() -> anyhow::Result<()> {
    let directory = Directory::new();
    let first = service(&directory.0, String::new());
    let nonce = first.gc.nonce.lock().unwrap().clone().unwrap();
    let (client, task) = start(first).await;
    assert!(canonical_id(&nonce));
    client.request("HEAD", &format!("/_internal/blob-gc/{nonce}"), Bytes::new()).await?;
    assert!(client.request("HEAD", "/_internal/blob-gc/invalid", Bytes::new()).await.is_err());
    let stranger = BlobClient::new(client.origin.clone(), "incorrect-key", true)?;
    assert!(stranger.request("HEAD", &format!("/_internal/blob-gc/{nonce}"), Bytes::new()).await.is_err());
    task.abort();
    let second = service(&directory.0, String::new());
    assert_ne!(second.gc.nonce.lock().unwrap().as_deref(), Some(nonce.as_str()));
    let (restarted, task) = start(second).await;
    assert!(restarted.request("HEAD", &format!("/_internal/blob-gc/{nonce}"), Bytes::new()).await.is_err());
    task.abort();
    Ok(())
}

#[tokio::test]
async fn failed_collection_never_advertises_a_valid_nonce() -> anyhow::Result<()> {
    let directory = Directory::new();
    let service = service(&directory.0, "postgres://localhost:1/missing".into());
    let nonce = service.gc.nonce.lock().unwrap().clone().unwrap();
    let (client, task) = start(service.clone()).await;
    assert!(client.request("POST", "/_internal/blob-gc", Bytes::new()).await.is_err());
    assert!(!client.accepts_gc_nonce(&nonce).await);
    assert!(!client.accepts_gc_nonce("").await);
    assert!(service.gc.nonce.lock().unwrap().is_none());
    task.abort();
    Ok(())
}

#[tokio::test]
#[ignore = "run alone with BLOB_TEST_DATABASE_URL: GC proof, real PG lock/commit and process-global config"]
async fn gc_proof_reference_survives_collection_boundaries() -> anyhow::Result<()> {
    let url = std::env::var("BLOB_TEST_DATABASE_URL")?;
    let schema = format!("eb_proof_{}", Uuid::new_v4().simple());
    let mut admin = PgConnection::connect(&url).await?;
    sqlx::query(&format!("CREATE SCHEMA {schema}")).execute(&mut admin).await?;
    let dsn = format!("{url}?options=-csearch_path%3D{schema}");
    let pool = PgPool::connect(&dsn).await?;
    sqlx::raw_sql(concat!(include_str!("../../../sql/001-schema.sql"),
        include_str!("../../../sql/003-image-directory.sql"))).execute(&pool).await?;
    sqlx::query("INSERT INTO users(id,username,secret_key_hash,display_name,region) VALUES('owner','owner','hash','Owner','asia')")
        .execute(&pool).await?;
    let directory = Directory::new();
    let edge_directory = Arc::new(Directory::new());
    let blob = append_service(&directory.0, dsn);
    let (client, task) = start(blob.clone()).await;
    let client = Arc::new(client);
    let edge_checks = Arc::new(AtomicU64::new(0));
    let edge_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let edge_origin = format!("http://{}", edge_listener.local_addr()?);
    let edge_files = edge_directory.clone();
    let checks = edge_checks.clone();
    let edge_task = tokio::spawn(async move {
        axum::serve(edge_listener, Router::new().route("/_internal/blobs/{id}",
            axum::routing::head(move |UrlPath(id): UrlPath<String>, headers: HeaderMap| {
                let files = edge_files.clone();
                let checks = checks.clone();
                async move {
                    assert_eq!(headers.get(KEY_HEADER).unwrap(), KEY);
                    checks.fetch_add(1, Ordering::Relaxed);
                    if tokio::fs::metadata(files.0.join(id)).await.is_ok() { StatusCode::OK }
                    else { StatusCode::NOT_FOUND }
                }
            }))).await.unwrap();
    });
    // SAFETY: the explicitly isolated test initializes these LazyLocks once.
    unsafe {
        std::env::set_var("ISUREAL_BLOB_KEY", KEY);
        std::env::set_var("ISUREAL_BLOB_URL", &client.origin);
        std::env::set_var("ISUREAL_BLOB_WRITE", "1");
        std::env::set_var("ISUREAL_EDGE_BODY_ORIGINS", edge_origin);
        std::env::set_var("ISUREAL_EDGE_BODY_GC_PROOF", "1");
        std::env::set_var("ISUREAL_EDGE_BODY_PREHEAD", "1");
    }
    collect_after_initialize().await.unwrap();
    let before = gc_nonce_for_replication().unwrap();
    assert!(client.accepts_gc_nonce(&before).await);

    // Pin INSERT after its proof check, using a real PG trigger. A GC started
    // here must wait for the reference COMMIT, not merely the nonce response.
    const BARRIER: i64 = 0x47504301;
    sqlx::raw_sql(&format!("CREATE FUNCTION hold_image_insert() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN PERFORM pg_advisory_xact_lock({BARRIER}); RETURN NEW; END $$; CREATE TRIGGER hold_image_insert BEFORE INSERT ON image_objects FOR EACH ROW EXECUTE FUNCTION hold_image_insert();"))
        .execute(&pool).await?;
    let mut barrier = pool.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)").bind(BARRIER).execute(&mut *barrier).await?;
    let id = Uuid::new_v4().to_string();
    store_durable(&edge_directory.0, &id, b"durable-on-edge")?;
    let insert_pool = pool.clone();
    let insert_id = id.clone();
    let proof = before.clone();
    let insert = tokio::spawn(async move {
        insert_ref_deferred(&insert_pool, "europe", &insert_id, "owner", Some(&proof)).await
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let waiting: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM pg_locks WHERE locktype='advisory' AND objid::bigint=$1 AND NOT granted)")
                .bind(BARRIER).fetch_one(&pool).await.unwrap();
            if waiting { break; }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }).await?;
    assert_eq!(edge_checks.load(Ordering::Relaxed), 0, "matching proof needs no WAN HEAD");
    let mut probe = pool.begin().await?;
    let could_collect: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
        .bind(LOCK_ID).fetch_one(&mut *probe).await?;
    assert!(!could_collect, "reference left GC unlocked before COMMIT");
    probe.rollback().await?;
    let gc_service = blob.clone();
    let gc = tokio::spawn(async move {
        blob_gc(State(gc_service), axum::http::Request::builder()
            .method("POST").uri("/_internal/blob-gc").header(KEY_HEADER, KEY)
            .body(Body::empty()).unwrap()).await
    });
    tokio::time::timeout(Duration::from_secs(3), async {
        while blob.gc.nonce.lock().unwrap().is_some() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }).await?;
    assert!(!gc.is_finished(), "GC cannot pass the reference's shared lock");
    assert!(!client.accepts_gc_nonce(&before).await, "busy GC must not match a nonce");
    gc.abort();
    assert!(blob.gc.serial.try_lock().is_err(), "cancelled HTTP caller must not release the GC worker");
    barrier.rollback().await?;
    insert.await?.unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        while blob.gc.nonce.lock().unwrap().is_none() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }).await?;
    sqlx::query("DROP TRIGGER hold_image_insert ON image_objects").execute(&pool).await?;
    client.put(&id, Bytes::from_static(b"durable-on-edge")).await?;
    collect_after_initialize().await.unwrap();
    assert_eq!(client.get(&id).await?, b"durable-on-edge", "committed reference survives GC and later shipping");

    // initialize removes the previous run's references before blob collection.
    // AppendStore truncates only when none of its records remain referenced.
    sqlx::query("DELETE FROM image_objects WHERE id=$1").bind(&id).execute(&pool).await?;

    // A resumed early shipment followed by a GC, before owner admission, must
    // not reuse the edge's old nonce to commit an already deleted body.
    let old_nonce = gc_nonce_for_replication().unwrap();
    let missing = Uuid::new_v4().to_string();
    store_durable(&edge_directory.0, &missing, b"pending")?;
    client.put(&missing, Bytes::from_static(b"pending")).await?;
    fs::remove_file(edge_directory.0.join(&missing))?;
    collect_after_initialize().await.unwrap();
    assert!(!client.exists(&missing).await?);
    let rejected = insert_ref_deferred(&pool, "europe", &missing, "owner", Some(&old_nonce)).await;
    assert!(rejected.is_err(), "pre-initialize proof must not revive a missing body");
    let referenced: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM image_objects WHERE id=$1)")
        .bind(&missing).fetch_one(&pool).await?;
    assert!(!referenced);

    // Stale/missing metadata (including an old binary) is a HEAD fallback,
    // not a rejection of an otherwise present durable edge copy.
    let stale = Uuid::new_v4().to_string();
    store_durable(&edge_directory.0, &stale, b"still-present")?;
    let checks_before = edge_checks.load(Ordering::Relaxed);
    insert_ref_deferred(&pool, "europe", &stale, "owner", Some(&old_nonce)).await.unwrap();
    assert!(edge_checks.load(Ordering::Relaxed) > checks_before);
    let legacy = Uuid::new_v4().to_string();
    store_durable(&edge_directory.0, &legacy, b"legacy")?;
    insert_ref_deferred(&pool, "europe", &legacy, "owner", None).await.unwrap();
    edge_task.abort();
    task.abort();
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE")).execute(&mut admin).await?;
    Ok(())
}

#[tokio::test]
async fn private_route_rejects_missing_wrong_keys_and_serves_exact_bytes_after_restart() {
    let directory = Directory::new();
    let service = service(&directory.0, String::new());
    let id = Uuid::new_v4().to_string();
    for key in [None, Some("wrong-key")] {
        let mut request = axum::http::Request::builder()
            .method("PUT")
            .uri(format!("/_internal/blobs/{id}"));
        if let Some(key) = key {
            request = request.header(KEY_HEADER, key);
        }
        let response = router(service.clone())
            .oneshot(request.body(Body::from("bad")).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        assert!(!directory.0.exists());
    }
    let (client, task) = start(service.clone()).await;
    assert!(!client.exists(&id).await.unwrap());
    client
        .put(&id, Bytes::from_static(b"stored-durable-body"))
        .await
        .unwrap();
    assert!(client.exists(&id).await.unwrap());
    task.abort();
    let _ = task.await;
    let (client, task) = start(service).await;
    assert_eq!(client.get(&id).await.unwrap(), b"stored-durable-body");
    // E105：HEAD は本体の有無だけ（旧形式の個別ファイル）。無い ID は 404＝false
    assert!(client.exists(&id).await.unwrap());
    assert!(!client.exists(&Uuid::new_v4().to_string()).await.unwrap());
    assert!(
        client
            .put(&id, Bytes::from_static(b"changed"))
            .await
            .is_err()
    );
    assert_eq!(client.get(&id).await.unwrap(), b"stored-durable-body");
    task.abort();
}

#[tokio::test]
#[ignore = "requires BLOB_TEST_DATABASE_URL for an isolated PostgreSQL 16"]
async fn external_transaction_gc_rollback_and_legacy_backfill() -> anyhow::Result<()> {
    let url = std::env::var("BLOB_TEST_DATABASE_URL")?;
    let schema = format!("blob_test_{}", Uuid::new_v4().simple());
    let mut admin = PgConnection::connect(&url).await?;
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&mut admin)
        .await?;
    let dsn = format!("{url}?options=-csearch_path%3D{schema}");
    let pool = PgPool::connect(&dsn).await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../sql/001-schema.sql"),
        include_str!("../../../sql/003-image-directory.sql")
    ))
    .execute(&pool)
    .await?;
    sqlx::query("INSERT INTO users(id,username,secret_key_hash,display_name,region) VALUES('owner','owner','hash','Owner','asia')").execute(&pool).await?;
    let directory = Directory::new();
    let (client, task) = start(service(&directory.0, dsn)).await;
    let id = Uuid::new_v4().to_string();
    let bytes = Bytes::from(vec![0x7b; 946 * 1024]);
    let mut tx = pool.begin().await?;
    insert_with(&mut tx, &id, "owner", bytes.clone(), Some(&client))
        .await
        .unwrap();
    assert!(
        sqlx::query_scalar::<_, String>("SELECT id FROM image_objects WHERE id=$1")
            .bind(&id)
            .fetch_optional(&pool)
            .await?
            .is_none()
    );
    let mut gc = Box::pin(client.request("POST", "/_internal/blob-gc", Bytes::new()));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut gc)
            .await
            .is_err()
    );
    tx.commit().await?;
    gc.await?;
    let row: (Vec<u8>, bool) =
        sqlx::query_as("SELECT data,blob_external FROM image_objects WHERE id=$1")
            .bind(&id)
            .fetch_one(&pool)
            .await?;
    assert!(row.0.is_empty() && row.1);
    assert_eq!(client.get(&id).await?, bytes);
    let orphan = Uuid::new_v4().to_string();
    let mut tx = pool.begin().await?;
    insert_with(
        &mut tx,
        &orphan,
        "owner",
        Bytes::from_static(b"rollback"),
        Some(&client),
    )
    .await
    .unwrap();
    tx.rollback().await?;
    client
        .request("POST", "/_internal/blob-gc", Bytes::new())
        .await?;
    assert!(!directory.0.join(orphan).exists());
    assert!(directory.0.join(&id).exists());
    // Disable writes and restore the original body before removing reader support.
    let restored = client.get(&id).await?;
    sqlx::query("UPDATE image_objects SET data=$1,blob_external=false WHERE id=$2")
        .bind(restored)
        .bind(&id)
        .execute(&pool)
        .await?;
    client
        .request("POST", "/_internal/blob-gc", Bytes::new())
        .await?;
    assert!(!directory.0.join(&id).exists());
    let loaded = load(&pool, &id).await.unwrap().unwrap();
    assert_eq!(loaded.data, bytes);
    assert!(!loaded.external);
    task.abort();
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&mut admin)
        .await?;
    Ok(())
}

#[tokio::test]
#[ignore = "run alone with BLOB_TEST_DATABASE_URL: EB resume/GC ordering, configures blob client"]
async fn deferred_reference_rejects_a_body_collected_before_reference_commit() -> anyhow::Result<()> {
    let url = std::env::var("BLOB_TEST_DATABASE_URL")?;
    let schema = format!("eb_gc_test_{}", Uuid::new_v4().simple());
    let mut admin = PgConnection::connect(&url).await?;
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&mut admin)
        .await?;
    let dsn = format!("{url}?options=-csearch_path%3D{schema}");
    let pool = PgPool::connect(&dsn).await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../sql/001-schema.sql"),
        include_str!("../../../sql/003-image-directory.sql")
    ))
    .execute(&pool)
    .await?;
    sqlx::query("INSERT INTO users(id,username,secret_key_hash,display_name,region) VALUES('owner','owner','hash','Owner','asia')")
        .execute(&pool).await?;
    let directory = Directory::new();
    let (client, task) = start(service(&directory.0, dsn)).await;
    // SAFETY: this ignored test runs alone and initializes the client after setup.
    let client = Arc::new(client);
    let edge_bodies = Arc::new(std::sync::Mutex::new(HashMap::<String, bool>::new()));
    let edge_checks = Arc::new(AtomicU64::new(0));
    let edge_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let edge_origin = format!("http://{}", edge_listener.local_addr()?);
    let bodies = edge_bodies.clone();
    let checks = edge_checks.clone();
    let primary = client.clone();
    let edge_pool = pool.clone();
    let edge_router = Router::new().route("/_internal/blobs/{id}", axum::routing::head(
        move |UrlPath(id): UrlPath<String>, headers: HeaderMap| {
            let bodies = bodies.clone();
            let checks = checks.clone();
            let primary = primary.clone();
            let pool = edge_pool.clone();
            async move {
                assert_eq!(headers.get(KEY_HEADER).unwrap(), KEY);
                checks.fetch_add(1, Ordering::Relaxed);
                // The reference transaction must already exclude GC while HEAD runs.
                let mut tx = pool.begin().await.unwrap();
                let gc_could_start: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock($1)")
                    .bind(LOCK_ID).fetch_one(&mut *tx).await.unwrap();
                assert!(!gc_could_start, "HEAD must run inside the shared GC lock");
                tx.rollback().await.unwrap();
                let handoff = bodies.lock().unwrap().get(&id).copied();
                match handoff {
                    Some(false) => StatusCode::OK,
                    Some(true) => {
                        // First primary HEAD missed, then shipping finished before edge HEAD.
                        primary.put(&id, Bytes::from_static(b"handed-off")).await.unwrap();
                        bodies.lock().unwrap().remove(&id);
                        StatusCode::NOT_FOUND
                    }
                    None => StatusCode::NOT_FOUND,
                }
            }
        }
    ));
    let edge_task = tokio::spawn(async move { axum::serve(edge_listener, edge_router).await.unwrap() });
    let failed_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let failed_origin = format!("http://{}", failed_listener.local_addr()?);
    let failed_task = tokio::spawn(async move {
        axum::serve(failed_listener, Router::new().fallback(|| async { StatusCode::SERVICE_UNAVAILABLE }))
            .await.unwrap()
    });
    unsafe {
        std::env::set_var("ISUREAL_BLOB_KEY", KEY);
        std::env::set_var("ISUREAL_BLOB_URL", &client.origin);
        std::env::set_var("ISUREAL_BLOB_WRITE", "1");
        std::env::set_var("ISUREAL_EDGE_BODY_ORIGINS", format!("{failed_origin},{edge_origin}"));
    }
    let id = Uuid::new_v4().to_string();
    // Resume can ship a pending body before the original owner's request has
    // inserted its reference. Successful PUT makes the edge remove its copy.
    client.put(&id, Bytes::from_static(b"pending-body")).await?;
    client.request("POST", "/_internal/blob-gc", Bytes::new()).await?;
    assert!(!client.exists(&id).await?);
    let result = insert_ref_deferred(&pool, "asia", &id, "owner", None).await;
    let referenced: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM image_objects WHERE id=$1)")
        .bind(&id).fetch_one(&pool).await?;
    let primary_id = Uuid::new_v4().to_string();
    client.put(&primary_id, Bytes::from_static(b"already-shipped")).await?;
    let checks_before = edge_checks.load(Ordering::Relaxed);
    let primary_result = insert_ref_deferred(&pool, "asia", &primary_id, "owner", None).await;
    assert_eq!(edge_checks.load(Ordering::Relaxed), checks_before, "primary hit needs no WAN HEAD");
    let edge_id = Uuid::new_v4().to_string();
    edge_bodies.lock().unwrap().insert(edge_id.clone(), false);
    let edge_result = insert_ref_deferred(&pool, "asia", &edge_id, "owner", None).await;
    let handoff_id = Uuid::new_v4().to_string();
    edge_bodies.lock().unwrap().insert(handoff_id.clone(), true);
    let handoff_result = insert_ref_deferred(&pool, "asia", &handoff_id, "owner", None).await;
    // Once referenced, later shipping followed by GC must preserve the body.
    client.put(&edge_id, Bytes::from_static(b"edge-copy")).await?;
    client.request("POST", "/_internal/blob-gc", Bytes::new()).await?;
    let bodies_survived = client.exists(&primary_id).await?
        && client.exists(&edge_id).await? && client.exists(&handoff_id).await?;
    edge_task.abort();
    failed_task.abort();
    task.abort();
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&mut admin).await?;
    assert!(result.is_err(), "deferred reference accepted a collected body");
    assert!(!referenced, "missing body must not leave a committed reference");
    assert!(primary_result.is_ok(), "primary body should be accepted: {primary_result:?}");
    assert!(edge_result.is_ok(), "a failed origin must not hide another edge: {edge_result:?}");
    assert!(handoff_result.is_ok(), "must recheck primary after edge removed its copy: {handoff_result:?}");
    assert!(bodies_survived, "GC removed a body after its reference committed");
    Ok(())
}

#[tokio::test]
#[ignore = "requires BLOB_TEST_DATABASE_URL; isolated transfer microbenchmark"]
async fn insertion_microbenchmark() -> anyhow::Result<()> {
    let url = std::env::var("BLOB_TEST_DATABASE_URL")?;
    let mut connection = PgConnection::connect(&url).await?;
    let schema = format!("blob_perf_{}", Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE SCHEMA {schema};"))
        .execute(&mut connection)
        .await?;
    sqlx::query(&format!("SET search_path TO {schema}"))
        .execute(&mut connection)
        .await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../sql/001-schema.sql"),
        include_str!("../../../sql/003-image-directory.sql")
    ))
    .execute(&mut connection)
    .await?;
    sqlx::query("ALTER TABLE image_objects ALTER COLUMN data SET STORAGE EXTERNAL")
        .execute(&mut connection)
        .await?;
    sqlx::query("INSERT INTO users(id,username,secret_key_hash,display_name,region) VALUES('owner','owner','hash','Owner','asia')").execute(&mut connection).await?;
    let directory = Directory::new();
    let (client, task) = start(service(&directory.0, String::new())).await;
    let bytes = Bytes::from(vec![0xa7; 946 * 1024]);
    for round in 1..=3 {
        for external in [false, true] {
            let before: String = sqlx::query_scalar("SELECT pg_current_wal_insert_lsn()::text")
                .fetch_one(&mut connection)
                .await?;
            let start = std::time::Instant::now();
            for _ in 0..30 {
                let id = Uuid::new_v4().to_string();
                let mut tx = connection.begin().await?;
                insert_with(
                    &mut tx,
                    &id,
                    "owner",
                    bytes.clone(),
                    external.then_some(&client),
                )
                .await
                .unwrap();
                tx.commit().await?;
            }
            let ms = start.elapsed().as_secs_f64() * 1000.0 / 30.0;
            let wal: i64 = sqlx::query_scalar(
                "SELECT pg_wal_lsn_diff(pg_current_wal_insert_lsn(),$1::pg_lsn)::bigint",
            )
            .bind(before)
            .fetch_one(&mut connection)
            .await?;
            println!("A7 round={round} external={external} mean_ms={ms:.3} wal_bytes={wal}");
        }
    }
    task.abort();
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&mut connection)
        .await?;
    Ok(())
}

// 追記方式：201 は同期後。再起動（開き直し＝走査）後も同じ bytes を返し、違う本体は拒否する。
// 旧形式の個別ファイルも同じ GET で読める（混在読み）。個別ファイルは新しく作らない。
#[tokio::test]
async fn append_mode_serves_after_restart_and_reads_legacy_files() {
    let directory = Directory::new();
    let legacy = Uuid::new_v4().to_string();
    store_durable(&directory.0, &legacy, b"legacy-body").unwrap();
    let id = Uuid::new_v4().to_string();
    let (client, task) = start(append_service(&directory.0, String::new())).await;
    client
        .put(&id, Bytes::from_static(b"appended-body"))
        .await
        .unwrap();
    assert!(!directory.0.join(&id).exists());
    assert_eq!(client.get(&legacy).await.unwrap(), b"legacy-body");
    task.abort();
    let _ = task.await;
    let (client, task) = start(append_service(&directory.0, String::new())).await;
    assert_eq!(client.get(&id).await.unwrap(), b"appended-body");
    assert_eq!(client.get(&legacy).await.unwrap(), b"legacy-body");
    // E105：HEAD は索引（blobs.dat）→旧形式の順に有無だけを答える
    assert!(client.exists(&id).await.unwrap());
    assert!(client.exists(&legacy).await.unwrap());
    assert!(!client.exists(&Uuid::new_v4().to_string()).await.unwrap());
    assert!(
        client
            .put(&id, Bytes::from_static(b"changed"))
            .await
            .is_err()
    );
    assert!(client.get(&Uuid::new_v4().to_string()).await.is_err());
    task.abort();
}

// 追記方式の初期化 GC：参照（blob_external=true の行）が残る間は blobs.dat を保ち、rollback した孤児は読めても
// 参照されない。参照が無くなれば空にする。旧形式の個別ファイルの孤児は従来どおり消す。
#[tokio::test]
#[ignore = "requires BLOB_TEST_DATABASE_URL for an isolated PostgreSQL 16"]
async fn append_mode_transaction_gc_and_mixed_legacy() -> anyhow::Result<()> {
    let url = std::env::var("BLOB_TEST_DATABASE_URL")?;
    let schema = format!("blob_test_{}", Uuid::new_v4().simple());
    let mut admin = PgConnection::connect(&url).await?;
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&mut admin)
        .await?;
    let dsn = format!("{url}?options=-csearch_path%3D{schema}");
    let pool = PgPool::connect(&dsn).await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../sql/001-schema.sql"),
        include_str!("../../../sql/003-image-directory.sql")
    ))
    .execute(&pool)
    .await?;
    sqlx::query("INSERT INTO users(id,username,secret_key_hash,display_name,region) VALUES('owner','owner','hash','Owner','asia')").execute(&pool).await?;
    let directory = Directory::new();
    let legacy_orphan = Uuid::new_v4().to_string();
    store_durable(&directory.0, &legacy_orphan, b"legacy-orphan").unwrap();
    let (client, task) = start(append_service(&directory.0, dsn.clone())).await;
    let id = Uuid::new_v4().to_string();
    let bytes = Bytes::from(vec![0x5a; 946 * 1024]);
    let mut tx = pool.begin().await?;
    insert_with(&mut tx, &id, "owner", bytes.clone(), Some(&client))
        .await
        .unwrap();
    // 参照の commit 前は GC が排他の勧告ロックで待つ
    let mut gc = Box::pin(client.request("POST", "/_internal/blob-gc", Bytes::new()));
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut gc)
            .await
            .is_err()
    );
    tx.commit().await?;
    let report: serde_json::Value = serde_json::from_slice(&gc.await?)?;
    assert_eq!(report["append_referenced"], 1);
    assert_eq!(report["append_truncated"], false);
    assert!(!directory.0.join(&legacy_orphan).exists());
    let mut tx = pool.begin().await?;
    let orphan = Uuid::new_v4().to_string();
    insert_with(
        &mut tx,
        &orphan,
        "owner",
        Bytes::from_static(b"rollback"),
        Some(&client),
    )
    .await
    .unwrap();
    tx.rollback().await?;
    // 外部行の本体は blob サービスから読む（load() はグローバルの CLIENT を要るので試験では使わない）
    assert_eq!(client.get(&id).await?, bytes);
    // 再起動して走査した索引からも読める
    task.abort();
    let _ = task.await;
    let (client, task) = start(append_service(&directory.0, dsn.clone())).await;
    assert_eq!(client.get(&id).await?, bytes);
    // 本体を PG へ戻して参照が無くなったら、GC が blobs.dat を空にする
    let restored = client.get(&id).await?;
    sqlx::query("UPDATE image_objects SET data=$1,blob_external=false WHERE id=$2")
        .bind(restored)
        .bind(&id)
        .execute(&pool)
        .await?;
    let report: serde_json::Value = serde_json::from_slice(
        &client
            .request("POST", "/_internal/blob-gc", Bytes::new())
            .await?,
    )?;
    assert_eq!(report["append_truncated"], true);
    assert_eq!(fs::metadata(directory.0.join(append::FILE_NAME))?.len(), 0);
    let loaded = load(&pool, &id).await.unwrap().unwrap();
    assert_eq!(loaded.data, bytes);
    assert!(!loaded.external);
    task.abort();
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&mut admin)
        .await?;
    Ok(())
}

// hdymac 反証（try/verify-blobstore）の再現：旧形式の個別ファイルにある ID へ違う本体を PUT しても拒否し、
// GET の内容は変わらない。同じ本体の PUT は冪等に成功し、blobs.dat に追記しない。
#[tokio::test]
async fn append_mode_keeps_legacy_ids_immutable() {
    let directory = Directory::new();
    let legacy = Uuid::new_v4().to_string();
    store_durable(&directory.0, &legacy, b"legacy-body").unwrap();
    let (client, task) = start(append_service(&directory.0, String::new())).await;
    assert!(
        client
            .put(&legacy, Bytes::from_static(b"changed-legacy"))
            .await
            .is_err()
    );
    assert_eq!(client.get(&legacy).await.unwrap(), b"legacy-body");
    client
        .put(&legacy, Bytes::from_static(b"legacy-body"))
        .await
        .unwrap();
    assert_eq!(
        fs::metadata(directory.0.join(append::FILE_NAME))
            .unwrap()
            .len(),
        0
    );
    assert_eq!(fs::read(directory.0.join(&legacy)).unwrap(), b"legacy-body");
    task.abort();
}

// 撤回（ISUREAL_BLOB_APPEND=0）：新しい本体は旧形式の個別ファイルへ書くが、既に blobs.dat にある本体は読み続け、
// その ID へ違う本体を書かせない。
#[tokio::test]
async fn append_write_off_still_reads_appended_bodies() {
    let directory = Directory::new();
    let appended = Uuid::new_v4().to_string();
    let (client, task) = start(append_service(&directory.0, String::new())).await;
    client
        .put(&appended, Bytes::from_static(b"appended"))
        .await
        .unwrap();
    task.abort();
    let _ = task.await;
    let service = Arc::new(BlobService {
        directory: directory.0.clone(),
        key: KEY.into(),
        dsn: String::new(),
        append: Some(append::AppendStore::open(&directory.0, MAX_BODY).unwrap()),
        append_write: false,
        gc: ServiceGc::default(),
    });
    let (client, task) = start(service).await;
    assert_eq!(client.get(&appended).await.unwrap(), b"appended");
    assert!(
        client
            .put(&appended, Bytes::from_static(b"other"))
            .await
            .is_err()
    );
    client
        .put(&appended, Bytes::from_static(b"appended"))
        .await
        .unwrap();
    assert!(!directory.0.join(&appended).exists());
    let fresh = Uuid::new_v4().to_string();
    client
        .put(&fresh, Bytes::from_static(b"legacy-write"))
        .await
        .unwrap();
    assert_eq!(fs::read(directory.0.join(&fresh)).unwrap(), b"legacy-write");
    assert_eq!(client.get(&fresh).await.unwrap(), b"legacy-write");
    task.abort();
}

// E105：PUT を PG 接続の外へ出した単独 INSERT。参照は blob_external=true の空行で、本体は PUT 済みのものを読む。
// 参照の無い本体（PUT だけ）は初期化の GC で消え、HEAD（exists）が false になる。GC の後も新しい投稿は通る。
#[tokio::test]
#[ignore = "requires BLOB_TEST_DATABASE_URL for an isolated PostgreSQL 16"]
async fn standalone_insert_puts_before_the_connection_and_gc_drops_unreferenced_bodies()
-> anyhow::Result<()> {
    let url = std::env::var("BLOB_TEST_DATABASE_URL")?;
    let schema = format!("blob_test_{}", Uuid::new_v4().simple());
    let mut admin = PgConnection::connect(&url).await?;
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&mut admin)
        .await?;
    let dsn = format!("{url}?options=-csearch_path%3D{schema}");
    let pool = PgPool::connect(&dsn).await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../sql/001-schema.sql"),
        include_str!("../../../sql/003-image-directory.sql")
    ))
    .execute(&pool)
    .await?;
    sqlx::query("INSERT INTO users(id,username,secret_key_hash,display_name,region) VALUES('owner','owner','hash','Owner','asia')").execute(&pool).await?;
    let directory = Directory::new();
    let (client, task) = start(append_service(&directory.0, dsn.clone())).await;
    let id = Uuid::new_v4().to_string();
    let bytes = Bytes::from(vec![0x5a; 300 * 1024]);
    insert_standalone_with(&pool, &id, "owner", bytes.clone(), Some(&client))
        .await
        .unwrap();
    let row: (Vec<u8>, bool) =
        sqlx::query_as("SELECT data,blob_external FROM image_objects WHERE id=$1")
            .bind(&id)
            .fetch_one(&pool)
            .await?;
    assert!(row.0.is_empty() && row.1);
    assert_eq!(client.get(&id).await?, bytes);
    // load() は static CLIENT（env）で外部本体を読むので、この試験では client.get で本体を確かめる（ccarch の E105 検証の指摘）
    let row: (Vec<u8>, bool) =
        sqlx::query_as("SELECT data,blob_external FROM image_objects WHERE id=$1")
            .bind(&id)
            .fetch_one(&pool)
            .await?;
    assert!(row.0.is_empty() && row.1);
    // PUT と共有ロックの間に GC が入った形：参照の無い本体は消え、HEAD は false。参照済みの本体は残る
    let orphan = Uuid::new_v4().to_string();
    client.put(&orphan, Bytes::from_static(b"orphan")).await?;
    assert!(client.exists(&orphan).await?);
    sqlx::query("DELETE FROM image_objects WHERE id=$1")
        .bind(&id)
        .execute(&pool)
        .await?;
    client
        .request("POST", "/_internal/blob-gc", Bytes::new())
        .await?;
    assert!(!client.exists(&orphan).await?);
    assert!(!client.exists(&id).await?);
    // GC の後の新しい投稿は通る（索引を作り直した blobs.dat に追記）
    let next = Uuid::new_v4().to_string();
    insert_standalone_with(&pool, &next, "owner", bytes.clone(), Some(&client))
        .await
        .unwrap();
    assert!(client.exists(&next).await?);
    assert_eq!(client.get(&next).await?, bytes);
    // 書き込み側の client が無ければ従来どおり本体を行に置く
    let inline = Uuid::new_v4().to_string();
    insert_standalone_with(&pool, &inline, "owner", bytes.clone(), None)
        .await
        .unwrap();
    let row: (Vec<u8>, bool) =
        sqlx::query_as("SELECT data,blob_external FROM image_objects WHERE id=$1")
            .bind(&inline)
            .fetch_one(&pool)
            .await?;
    assert!(row.0 == bytes && !row.1);
    task.abort();
    pool.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&mut admin)
        .await?;
    Ok(())
}

// A2：pack の受け口は鍵が無い・違うと 404、batch は入力順に長さ＋本文、無い ID は u32::MAX
#[tokio::test]
async fn image_pack_routes_require_the_key_and_keep_batch_order() {
    let directory = Directory::new();
    let service = service(&directory.0, String::new());
    let id = Uuid::new_v4().to_string();
    for key in [None, Some("wrong-key")] {
        for (method, uri, body) in [
            ("GET", format!("/_internal/image-pack/{id}"), Body::empty()),
            ("POST", "/_internal/image-pack/batch".to_owned(), Body::from(format!("[\"{id}\"]"))),
        ] {
            let mut request = axum::http::Request::builder().method(method).uri(uri);
            if let Some(key) = key {
                request = request.header(KEY_HEADER, key);
            }
            let response = router(service.clone()).oneshot(request.body(body).unwrap()).await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND);
        }
    }
    let keyed = |method: &str, uri: String, body: Body| {
        axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .header(KEY_HEADER, KEY)
            .body(body)
            .unwrap()
    };
    // 試験のプロセスでは pack が無い：単体は 404、batch は全件 u32::MAX
    for uri in [format!("/_internal/image-pack/{id}"), "/_internal/image-pack/not-a-uuid".to_owned()] {
        let response = router(service.clone()).oneshot(keyed("GET", uri, Body::empty())).await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
    }
    let response = router(service.clone())
        .oneshot(keyed("POST", "/_internal/image-pack/batch".into(), Body::from(format!("[\"{id}\",\"bad\"]"))))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(&body[..], &[0xff; 8][..]);
    for (body, status) in [
        (Body::from("{}"), StatusCode::BAD_REQUEST),
        (Body::from(serde_json::to_vec(&vec![id.clone(); PACK_BATCH_MAX_IDS + 1]).unwrap()), StatusCode::PAYLOAD_TOO_LARGE),
        (Body::from(vec![b' '; PACK_BATCH_MAX_REQUEST + 1]), StatusCode::PAYLOAD_TOO_LARGE),
    ] {
        let response = router(service.clone())
            .oneshot(keyed("POST", "/_internal/image-pack/batch".into(), body))
            .await
            .unwrap();
        assert_eq!(response.status(), status);
    }
    let empty = router(service)
        .oneshot(keyed("POST", "/_internal/image-pack/batch".into(), Body::from("[]")))
        .await
        .unwrap();
    assert_eq!(empty.status(), StatusCode::OK);
    assert!(to_bytes(empty.into_body(), 16).await.unwrap().is_empty());
}

#[test]
fn image_pack_batch_encoding_keeps_order_and_marks_missing() {
    let encoded = encode_pack_batch(&[
        Some(Bytes::from_static(b"abc")),
        None,
        Some(Bytes::new()),
        Some(Bytes::from_static(b"z")),
    ]);
    assert_eq!(
        &encoded[..],
        &[0, 0, 0, 3, b'a', b'b', b'c', 0xff, 0xff, 0xff, 0xff, 0, 0, 0, 0, 0, 0, 0, 1, b'z'][..]
    );
}
