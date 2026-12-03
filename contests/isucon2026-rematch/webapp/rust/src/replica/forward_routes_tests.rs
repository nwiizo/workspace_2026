use super::*;
use axum::Extension;
use std::io::{self, Write};
use tower::ServiceExt;

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct Dropped(Arc<tokio::sync::Notify>);
impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

#[tokio::test]
async fn forwarding_preserves_sse_wait_disconnect_large_profile_and_guard_log() {
    assert!(!local_read(&Method::GET, "/api/notifications"));
    assert!(!local_read(&Method::PUT, "/api/me/profile-image"));
    let db = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://test-only@127.0.0.1:1/unused")
        .unwrap();
    let context = Arc::new(crate::context::HandlerContext {
        db,
        config: crate::config::config_from_env(),
        ip_bans: crate::ip_ban_store::IpBanList::default(),
        window_version: tokio::sync::watch::channel(0).1,
    });
    let captured = Capture::default();
    let disconnected = Arc::new(tokio::sync::Notify::new());
    let drop_signal = disconnected.clone();
    let owner = axum::Router::new()
        .route(
            "/api/me/profile-image",
            axum::routing::put(crate::profile_image_api::put_profile_image_handler),
        )
        .route(
            "/api/notifications",
            axum::routing::get(move |req: Request| {
                let guard = Dropped(drop_signal.clone());
                async move {
                    // Model the owner's stagger delay, longer than LINK_TIMEOUT.
                    // The actual region/stagger calculation has its own unit tests.
                    let cancelled = req.uri().query() == Some("cancel");
                    let stream = futures_util::stream::once(async move {
                        let _guard = guard;
                        if cancelled {
                            std::future::pending::<()>().await;
                        }
                        tokio::time::sleep(LINK_TIMEOUT + Duration::from_millis(50)).await;
                        Ok::<_, io::Error>("data: {\"id\":\"after-stagger\"}\n\n")
                    });
                    Response::builder()
                        .header(header::CONTENT_TYPE, "text/event-stream")
                        .body(Body::from_stream(stream))
                        .unwrap()
                }
            }),
        )
        // Authentication has separate real middleware/authority tests. Keep
        // the real profile handler and action logger for this transport test.
        .layer(Extension(crate::session::Session {
            user_id: "profile-test".to_owned(),
            region: "europe".to_owned(),
            token: String::new(),
            token_hash: String::new(),
            created_at: chrono::Utc::now(),
        }))
        .layer(axum::middleware::from_fn_with_state(
            crate::action_log::ActionLog::new("info", captured.clone()),
            crate::action_log::action_log_middleware,
        ))
        .with_state(context);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, owner).await.unwrap() });
    let replica = tests::test_replica(origin);
    let app = axum::Router::new()
        .fallback(|| async { StatusCode::IM_A_TEAPOT })
        .layer(axum::middleware::from_fn_with_state(
            Some(replica),
            dispatch,
        ));
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/notifications")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/event-stream"
    );
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert_eq!(body, "data: {\"id\":\"after-stagger\"}\n\n");
    disconnected.notified().await; // the completed stream was dropped

    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/notifications?cancel")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    drop(response);
    tokio::time::timeout(Duration::from_secs(2), disconnected.notified())
        .await
        .expect("dropping the relay response must cancel the owner's SSE body");

    // Exactly 32MiB reaches the real profile handler. A matching JPEG prefix
    // prevents its early two-byte rejection, so it must consume the full body.
    let mut bytes = vec![0x55; 32 * 1024 * 1024];
    bytes[..4].copy_from_slice(&[0xff, 0xd8, 0xff, 0xd9]);
    let data = bytes::Bytes::from(bytes);
    let chunks = (0..1024).map(move |i| Ok::<_, io::Error>(data.slice(i * 32768..(i + 1) * 32768)));
    let response = app
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/api/me/profile-image")
                .header(header::CONTENT_TYPE, "image/jpeg")
                .header(header::CONTENT_LENGTH, 32 * 1024 * 1024)
                .header("x-client-ip", "192.0.2.77")
                .body(Body::from_stream(futures_util::stream::iter(chunks)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    assert!(
        std::str::from_utf8(&body)
            .unwrap()
            .contains("invalid_profile_image")
    );
    let log: serde_json::Value = serde_json::from_slice(&captured.0.lock().unwrap()).unwrap();
    assert_eq!(log["action"], "put_profile_image");
    assert_eq!(log["status"], 400);
    assert_eq!(log["abuse"], "invalid_image");
    assert_eq!(log["ip"], "192.0.2.77");
    server.abort();
    let _ = server.await;
}
