use super::*;
use axum::{Router, middleware, routing::get};
use futures_util::StreamExt as _;
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering},
};
use tower::ServiceExt as _;

fn streamed_response(polls: Arc<AtomicUsize>, length: Option<&'static str>) -> Response {
    let parts = [Bytes::from_static(b"ab"), Bytes::from_static(b"cdef")];
    let body = Body::from_stream(futures_util::stream::iter(parts).map(move |part| {
        polls.fetch_add(1, Ordering::Relaxed);
        Ok::<_, std::convert::Infallible>(part)
    }));
    let mut response = Response::new(body);
    if let Some(length) = length {
        response
            .headers_mut()
            .insert(header::CONTENT_LENGTH, HeaderValue::from_static(length));
    }
    response
}

#[tokio::test]
#[ignore = "isolated process: initializes the global access log from a temporary path"]
async fn access_log_records_stream_length_without_reading_or_changing_the_response() {
    let dir = std::env::temp_dir().join(format!("isureal-access-size-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let log = dir.join("access.ltsv");
    // This ignored test runs alone in its own process; no other request changes the environment.
    unsafe {
        std::env::set_var("ISUREAL_ACCESS_LOG", &log);
    }
    let polls = Arc::new(AtomicUsize::new(0));
    let export_polls = Arc::clone(&polls);
    let app = Router::new()
        .route(
            "/api/me/export",
            get(move || {
                let polls = Arc::clone(&export_polls);
                async move { streamed_response(polls, Some("6")) }
            }),
        )
        .route(
            "/unframed",
            get(|| async { streamed_response(Arc::default(), None) }),
        )
        .route(
            "/invalid-length",
            get(|| async { streamed_response(Arc::default(), Some("invalid")) }),
        )
        .route(
            "/fixed",
            get(|| async {
                let mut response = Response::new(Body::from("fixed"));
                // An exact body hint takes precedence, as before, even if a header disagrees.
                response
                    .headers_mut()
                    .insert(header::CONTENT_LENGTH, HeaderValue::from_static("99"));
                response
            }),
        )
        .layer(middleware::from_fn(access_log_middleware));

    let cases = [
        (Method::GET, "/api/me/export", "6", "abcdef"),
        (Method::HEAD, "/api/me/export", "0", ""),
        (Method::GET, "/unframed", "-", "abcdef"),
        (Method::GET, "/invalid-length", "-", "abcdef"),
        (Method::GET, "/fixed", "5", "fixed"),
    ];
    for (index, (method, uri, expected_size, expected_body)) in cases.into_iter().enumerate() {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method(method.clone())
                    .uri(uri)
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        if index == 0 {
            assert_eq!(
                polls.load(Ordering::Relaxed),
                0,
                "logging must not poll the streaming response"
            );
            assert_eq!(response.headers()[header::CONTENT_LENGTH], "6");
        }
        let body = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(body, expected_body);
        let deadline = Instant::now() + Duration::from_secs(5);
        let line = loop {
            let text = std::fs::read_to_string(&log).unwrap_or_default();
            if let Some(line) = text.lines().nth(index) {
                break line.to_owned();
            }
            assert!(Instant::now() < deadline, "access log was not flushed");
            tokio::time::sleep(Duration::from_millis(10)).await;
        };
        let fields: HashMap<_, _> = line
            .split('\t')
            .map(|field| field.split_once(':').unwrap())
            .collect();
        assert_eq!(fields["method"], method.as_str());
        assert_eq!(fields["uri"], uri);
        assert_eq!(fields["size"], expected_size, "{method} {uri}");
    }
    std::fs::remove_dir_all(dir).unwrap();
}
