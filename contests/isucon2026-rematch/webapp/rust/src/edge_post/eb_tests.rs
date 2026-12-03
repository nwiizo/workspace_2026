use std::sync::atomic::{AtomicBool, AtomicU16, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::Path;
use axum::routing::{post, put};

use super::*;

const KEY: &str = "isolated-eb-response-test-blob-key";
const JPEG: &[u8] = include_bytes!("../state/tiny.jpg");

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

async fn wait_for(mut ready: impl FnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !ready() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("edge body did not reach the expected state");
}

fn request() -> Request {
    let mut body = b"--EB\r\nContent-Disposition: form-data; name=\"caption\"\r\n\r\nhello\r\n--EB\r\nContent-Disposition: form-data; name=\"image\"; filename=\"photo.jpg\"\r\nContent-Type: image/jpeg\r\n\r\n".to_vec();
    body.extend_from_slice(JPEG);
    body.extend_from_slice(b"\r\n--EB--\r\n");
    Request::builder()
        .method(Method::POST)
        .uri("/api/posts")
        .header(header::CONTENT_TYPE, "multipart/form-data; boundary=EB")
        .header(crate::edge_body::BODY_HEADER, "untrusted-client-marker")
        .header(crate::edge_body::GC_HEADER, "00000000-0000-0000-0000-000000000001")
        .body(Body::from(body))
        .unwrap()
}

// Run alone: this exercises the production env-backed STORE and Edge::handle.
#[tokio::test]
#[ignore = "isolated process: configures EB store and loopback fake owner/blob; no DB"]
async fn deferred_body_survives_an_uncertain_owner_response() {
    let directory = std::env::temp_dir().join(format!("eb-response-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let accepting = Arc::new(AtomicBool::new(false));
    let puts = Arc::new(AtomicUsize::new(0));
    let saved = Arc::new(Mutex::new(std::collections::HashMap::new()));
    let sink = {
        let accepting = accepting.clone();
        let puts = puts.clone();
        let saved = saved.clone();
        serve(axum::Router::new().route(
            "/_internal/blobs/{id}",
            put(
                move |Path(id): Path<String>, headers: HeaderMap, body: Bytes| {
                    let accepting = accepting.clone();
                    let puts = puts.clone();
                    let saved = saved.clone();
                    async move {
                        assert_eq!(headers["x-isureal-blob-key"], KEY);
                        puts.fetch_add(1, Ordering::SeqCst);
                        if !accepting.load(Ordering::SeqCst) {
                            return StatusCode::SERVICE_UNAVAILABLE;
                        }
                        saved.lock().unwrap().insert(id, body);
                        StatusCode::CREATED
                    }
                },
            ),
        ))
        .await
    };
    // SAFETY: ignored test is run alone; all env reads below start after this setup.
    unsafe {
        std::env::set_var("ISUREAL_BLOB_KEY", KEY);
        std::env::set_var("ISUREAL_EDGE_BODY_DIR", &directory);
        std::env::set_var("ISUREAL_EDGE_BODY_SHIP_URL", sink);
    }
    let status = Arc::new(AtomicU16::new(503));
    let committed_id = Arc::new(Mutex::new(None));
    let full_retries = Arc::new(AtomicUsize::new(0));
    let owner = {
        let status = status.clone();
        let committed_id = committed_id.clone();
        let directory = directory.clone();
        let full_retries = full_retries.clone();
        serve(axum::Router::new().route(
            "/api/posts",
            post(move |headers: HeaderMap, body: Bytes| {
                let status = status.clone();
                let committed_id = committed_id.clone();
                let directory = directory.clone();
                let full_retries = full_retries.clone();
                async move {
                    assert!(!headers.contains_key(crate::edge_body::GC_HEADER),
                        "without a replica nonce, a client-supplied proof must be stripped");
                    if !headers.contains_key(crate::edge_body::BODY_HEADER) {
                        assert_eq!(status.load(Ordering::SeqCst), 421);
                        assert!(headers.contains_key(EDGE_HEADER));
                        assert_eq!(first_image(&headers, body).await.unwrap().as_ref(), JPEG);
                        full_retries.fetch_add(1, Ordering::SeqCst);
                        return StatusCode::CREATED;
                    }
                    let marker = headers[crate::edge_body::BODY_HEADER].to_str().unwrap();
                    assert!(marker.starts_with("edge-response-token;"));
                    let id = marker.rsplit(';').next().unwrap().to_owned();
                    assert_eq!(std::fs::read(directory.join(&id)).unwrap(), JPEG);
                    assert!(first_image(&headers, body).await.unwrap().is_empty());
                    // Model the real owner path: the handler commits, then dispatch
                    // replaces 201 with 503 if its journal becomes unhealthy.
                    *committed_id.lock().unwrap() = Some(id);
                    StatusCode::from_u16(status.load(Ordering::SeqCst)).unwrap()
                }
            }),
        ))
        .await
    };
    let edge = Edge {
        http: Client::builder(TokioExecutor::new()).build_http(),
        upstream: owner,
        token: "edge-response-token".into(),
        permits: tokio::sync::Semaphore::new(2),
    };
    for code in [503, 500, 502, 504, 201] {
        status.store(code, Ordering::SeqCst);
        accepting.store(false, Ordering::SeqCst);
        let before = puts.load(Ordering::SeqCst);
        let response = edge.handle(request()).await;
        assert_eq!(response.status().as_u16(), code);
        let id = committed_id.lock().unwrap().take().unwrap();
        assert!(
            std::fs::read(directory.join(&id)).is_ok_and(|data| data == JPEG),
            "{code} does not prove rollback; retain the committed image"
        );
        wait_for(|| puts.load(Ordering::SeqCst) > before).await;
        assert!(directory.join(&id).exists());
        accepting.store(true, Ordering::SeqCst);
        wait_for(|| !directory.join(&id).exists()).await;
        assert_eq!(saved.lock().unwrap().get(&id).unwrap().as_ref(), JPEG);
    }
    // Explicit rejections still clean up; 421 retries with the original body.
    for code in [400, 401, 403, 409, 422, 421] {
        status.store(code, Ordering::SeqCst);
        let before = puts.load(Ordering::SeqCst);
        let response = edge.handle(request()).await;
        assert_eq!(
            response.status().as_u16(),
            if code == 421 { 201 } else { code }
        );
        let id = committed_id.lock().unwrap().take().unwrap();
        assert!(!directory.join(&id).exists());
        assert_eq!(puts.load(Ordering::SeqCst), before);
        assert!(!saved.lock().unwrap().contains_key(&id));
    }
    assert_eq!(full_retries.load(Ordering::SeqCst), 1);
    std::fs::remove_dir_all(directory).unwrap();
}

// Run alone: EB2 starts shipping before the owner answers, so asia2 can answer the owner's HEAD.
#[tokio::test]
#[ignore = "isolated process: configures EB store with ISUREAL_EDGE_BODY_SHIP_EARLY=1; no DB"]
async fn early_ship_reaches_blob_before_owner_commit() {
    let directory = std::env::temp_dir().join(format!("eb-early-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&directory).unwrap();
    let saved = Arc::new(Mutex::new(std::collections::HashMap::<String, Bytes>::new()));
    let puts = Arc::new(AtomicUsize::new(0));
    let sink = {
        let saved = saved.clone();
        let puts = puts.clone();
        serve(axum::Router::new().route(
            "/_internal/blobs/{id}",
            put(move |Path(id): Path<String>, headers: HeaderMap, body: Bytes| {
                let saved = saved.clone();
                let puts = puts.clone();
                async move {
                    assert_eq!(headers["x-isureal-blob-key"], KEY);
                    puts.fetch_add(1, Ordering::SeqCst);
                    saved.lock().unwrap().insert(id, body);
                    StatusCode::CREATED
                }
            }),
        ))
        .await
    };
    // SAFETY: ignored test is run alone; all env reads below start after this setup.
    unsafe {
        std::env::set_var("ISUREAL_BLOB_KEY", KEY);
        std::env::set_var("ISUREAL_EDGE_BODY_DIR", &directory);
        std::env::set_var("ISUREAL_EDGE_BODY_SHIP_URL", sink);
        std::env::set_var("ISUREAL_EDGE_BODY_SHIP_EARLY", "1");
    }
    let status = Arc::new(AtomicU16::new(201));
    let seen = Arc::new(Mutex::new(Vec::<String>::new()));
    let owner = {
        let status = status.clone();
        let saved = saved.clone();
        let seen = seen.clone();
        serve(axum::Router::new().route(
            "/api/posts",
            post(move |headers: HeaderMap, body: Bytes| {
                let status = status.clone();
                let saved = saved.clone();
                let seen = seen.clone();
                async move {
                    if !headers.contains_key(crate::edge_body::BODY_HEADER) {
                        // 421 retry: the edge resends the in-memory body even after the early ship removed its file.
                        assert_eq!(status.load(Ordering::SeqCst), 421);
                        assert!(headers.contains_key(EDGE_HEADER));
                        assert_eq!(first_image(&headers, body).await.unwrap().as_ref(), JPEG);
                        return StatusCode::CREATED;
                    }
                    let marker = headers[crate::edge_body::BODY_HEADER].to_str().unwrap();
                    let id = marker.rsplit(';').next().unwrap().to_owned();
                    assert!(first_image(&headers, body).await.unwrap().is_empty());
                    // The owner's HEAD on asia2 succeeds before it commits (no WAN HEAD to the edge).
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while !saved.lock().unwrap().contains_key(&id) {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    })
                    .await
                    .expect("body was not shipped before the owner answered");
                    seen.lock().unwrap().push(id);
                    StatusCode::from_u16(status.load(Ordering::SeqCst)).unwrap()
                }
            }),
        ))
        .await
    };
    let edge = Edge {
        http: Client::builder(TokioExecutor::new()).build_http(),
        upstream: owner,
        token: "edge-early-token".into(),
        permits: tokio::sync::Semaphore::new(2),
    };
    for code in [201, 503, 400, 421] {
        status.store(code, Ordering::SeqCst);
        let response = edge.handle(request()).await;
        assert_eq!(response.status().as_u16(), if code == 421 { 201 } else { code });
        let id = seen.lock().unwrap().pop().unwrap();
        assert_eq!(saved.lock().unwrap().get(&id).unwrap().as_ref(), JPEG);
        wait_for(|| !directory.join(&id).exists()).await;
    }
    // One PUT per post: the response path must not ship again.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(puts.load(Ordering::SeqCst), 4);
    std::fs::remove_dir_all(directory).unwrap();
}
