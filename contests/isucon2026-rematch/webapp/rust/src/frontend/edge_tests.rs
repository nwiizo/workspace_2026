use std::convert::Infallible;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::body::{Body, Bytes, HttpBody as _, to_bytes};
use axum::extract::Request;
use axum::http::{StatusCode, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json, Router};
use futures_util::StreamExt;
use tower::ServiceExt;

use crate::request_drain::ListenerKind;

async fn reply(req: Request, side: &str) -> Response {
    let host = req.headers().get(header::HOST).cloned();
    let auth = req.headers().contains_key("x-isureal-regional-auth");
    let session = req
        .headers()
        .contains_key(crate::session::RELAY_SESSION_HEADER);
    let uri = req.uri().to_string();
    match to_bytes(req.into_body(), usize::MAX).await {
        Ok(body) => Json(serde_json::json!({
            "side": side, "uri": uri, "bytes": body.len(),
            "host": host.and_then(|h| h.to_str().ok().map(str::to_owned)),
            "auth": auth, "session": session,
        }))
        .into_response(),
        Err(_) => StatusCode::BAD_REQUEST.into_response(),
    }
}

fn app(kind: ListenerKind) -> Router {
    Router::new()
        .fallback(|req: Request| reply(req, "replica"))
        .layer(middleware::from_fn(super::relay_middleware))
        .layer(Extension(kind))
}

fn request(path: &str, body: Body) -> Request {
    Request::builder()
        .method(if body.is_end_stream() {
            "GET"
        } else if path == "/api/me/profile-image" {
            "PUT"
        } else {
            "POST"
        })
        .uri(path)
        .header(header::HOST, "attacker.invalid")
        .header("x-isureal-regional-auth", "untrusted")
        .header(crate::session::RELAY_SESSION_HEADER, "untrusted")
        .body(body)
        .unwrap()
}

async fn json(response: Response) -> serde_json::Value {
    assert_eq!(response.status(), StatusCode::OK);
    serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap()
}

struct Dropped(Arc<AtomicBool>);
impl Drop for Dropped {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// Same middleware seam exists before the feature: /api/me must reach the
/// owner, while history stays local. Run alone because config uses LazyLock.
#[tokio::test]
#[ignore = "isolated process: public edge ingress config and loopback owner, no DB"]
async fn direct_edge_preserves_nginx_routes_and_body_boundaries() {
    let static_dir = std::env::temp_dir().join(format!("edge-static-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&static_dir).unwrap();
    std::fs::write(static_dir.join("index.html"), "edge-static-index").unwrap();
    let dropped = Arc::new(AtomicBool::new(false));
    let sse_drop = dropped.clone();
    let owner = Router::new().fallback(move |req: Request| {
        let dropped = sse_drop.clone();
        async move {
            if req.uri().path() != "/api/notifications" {
                return reply(req, "owner").await;
            }
            let stream =
                futures_util::stream::unfold((0, Dropped(dropped)), |(n, guard)| async move {
                    if n == 0 {
                        tokio::time::sleep(Duration::from_millis(100)).await;
                    } else {
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                    // Keep writing after the first SSE event to observe socket cancellation.
                    let data = if n == 0 {
                        Bytes::from_static(b"id: 42\nevent: posting-window\ndata: europe\n\n")
                    } else {
                        Bytes::from(vec![b' '; 64 * 1024])
                    };
                    Some((Ok::<_, Infallible>(data), (n + 1, guard)))
                });
            (
                [(header::CONTENT_TYPE, "text/event-stream")],
                Body::from_stream(stream),
            )
                .into_response()
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    // SAFETY: this ignored test is invoked alone before any config-backed code.
    unsafe {
        std::env::set_var("ISUREAL_EDGE_FRONTEND", "1");
        std::env::set_var("ISUREAL_STATIC_DIR", &static_dir);
        std::env::set_var("ISUREAL_STATE_REPLICA_ID", "europe");
        std::env::set_var("ISUREAL_STATE_FORWARD_TO", format!("http://{address}"));
        std::env::remove_var("ISUREAL_RELAY");
        std::env::remove_var("ISUREAL_RELAY_REPLICA");
    }
    let owner_task = tokio::spawn(async move { axum::serve(listener, owner).await.unwrap() });
    let direct = app(ListenerKind::Direct);
    for (path, side) in [
        ("/api/me", "owner"),
        ("/api/posts", "owner"), // no edge worker => nginx backup
        ("/api/posts/p1", "owner"),
        ("/api/feeds/fof", "owner"),
        ("/api/me/profile-image", "owner"),
        ("/api/friend-requests", "owner"),
        ("/api/auth/login", "replica"),
        ("/api/auth/logout", "replica"),
        ("/api/me/export", "replica"),
        ("/api/memories?month=2026-10", "replica"),
        ("/api/memories/2026-10-01", "replica"),
        ("/api/images/image?sig=abc", "replica"),
        ("/api/images", "owner"),
        ("/api/me/export/extra", "owner"),
    ] {
        let value = json(
            direct
                .clone()
                .oneshot(request(path, Body::empty()))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(value["side"], side, "route {path}");
        assert_eq!(value["host"], "europe.isureal.internal");
        assert_eq!(value["auth"], false, "public proof reached {path}");
        assert_eq!(value["session"], false, "public session reached {path}");
        assert!(value["uri"].as_str().unwrap().ends_with(path));
    }
    for path in ["/index.html", "/spa/route"] {
        let response = direct
            .clone()
            .oneshot(request(path, Body::empty()))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            to_bytes(response.into_body(), 1024).await.unwrap(),
            "edge-static-index"
        );
    }
    std::fs::remove_dir_all(static_dir).unwrap();
    let private = json(
        app(ListenerKind::Proxied)
            .oneshot(request("/api/me", Body::empty()))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(private["side"], "replica");
    assert_eq!(private["host"], "attacker.invalid");
    assert_eq!(
        private["auth"], true,
        "private replica ingress must not lose internal proofs"
    );

    let limit = 32 * 1024 * 1024;
    for path in ["/api/me/profile-image", "/api/auth/login"] {
        let value = json(
            direct
                .clone()
                .oneshot(request(path, Body::from(vec![0; limit])))
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(value["bytes"], limit);
        let mut req = request(path, Body::empty());
        req.headers_mut()
            .insert(header::CONTENT_LENGTH, (limit + 1).into());
        let response = direct.clone().oneshot(req).await.unwrap();
        assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(response.headers()[header::CONNECTION], "close");
        let stream = futures_util::stream::iter([
            Ok::<_, Infallible>(Bytes::from(vec![0; limit])),
            Ok(Bytes::from_static(b"x")),
        ]);
        let response = direct
            .clone()
            .oneshot(request(path, Body::from_stream(stream)))
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            StatusCode::PAYLOAD_TOO_LARGE,
            "chunked {path}"
        );
        assert_eq!(response.headers()[header::CONNECTION], "close");
    }
    let response = direct
        .clone()
        .oneshot(request("/api/notifications", Body::empty()))
        .await
        .unwrap();
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/event-stream"
    );
    let mut stream = response.into_body().into_data_stream();
    let event = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(event, "id: 42\nevent: posting-window\ndata: europe\n\n");
    drop(stream);
    tokio::time::timeout(Duration::from_secs(5), async {
        while !dropped.load(Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("SSE disconnect did not cancel owner stream");
    owner_task.abort();

    // Paused clock only after real sockets are no longer needed. Empty chunks
    // cannot extend idle timeout; progress may exceed 60s in total.
    tokio::time::pause();
    let idle = Body::from_stream(futures_util::stream::pending::<Result<Bytes, Infallible>>());
    let response = direct
        .clone()
        .oneshot(request("/api/auth/login", idle))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
    let progress = futures_util::stream::unfold(0, |n| async move {
        if n == 3 {
            return None;
        }
        tokio::time::sleep(Duration::from_secs(40)).await;
        Some((Ok::<_, Infallible>(Bytes::from_static(b"x")), n + 1))
    });
    let value = json(
        direct
            .oneshot(request("/api/auth/login", Body::from_stream(progress)))
            .await
            .unwrap(),
    )
    .await;
    assert_eq!(value["bytes"], 3);
}
