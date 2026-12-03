use super::*;
use super::dispatch::*;
use tower::ServiceExt;

async fn install_owner() -> Arc<Journal> {
    let mut journal = Journal::new(
        ["europe".to_owned(), "america".to_owned()],
        HeaderValue::from_static("test-only-dispatch-uri-journal-0000"),
    );
    journal.ack_sync = false;
    journal.ack_auth_only = true;
    let journal = Arc::new(journal);
    crate::state::replication::install_test_owner(journal.clone()).await;
    journal
}

fn request(method: Method, uri: &str) -> Request {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("X-Client-IP", "203.0.113.9")
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
#[ignore = "run alone: installs the process-wide owner"]
async fn diagnostics_preserve_method_path_and_stage_without_query() {
    let journal = install_owner().await;
    let observed = Arc::new(Mutex::new(Vec::new()));
    let output = observed.clone();
    let handler_journal = journal.clone();
    let app = crate::server::owner_middleware_for_test(
        axum::Router::new().fallback(move || {
            let output = output.clone();
            let journal = handler_journal.clone();
            async move {
                assert!(journal.requests.try_write().is_err());
                request_stage("body");
                let (count, lines) = gate_holders(5);
                if cfg!(feature = "measure") {
                    assert_eq!(count, 1);
                    assert_eq!(lines.len(), 1);
                    output.lock().unwrap().extend(lines);
                } else {
                    assert_eq!(count, 0);
                    assert!(lines.is_empty());
                }
                StatusCode::OK
            }
        }),
        true,
    );
    for (method, uri) in [
        (
            Method::GET,
            "/api/images/12345678-1234-1234-1234-123456789abc?signature=test-only-secret&exp=1234",
        ),
        (Method::POST, "/api/posts?token=test-only-secret"),
        (Method::PATCH, "/api/posts/post-id?token=test-only-secret"),
    ] {
        assert_eq!(
            app.clone()
                .oneshot(request(method, uri))
                .await
                .unwrap()
                .status(),
            StatusCode::OK
        );
        assert!(journal.requests.try_write().is_ok());
        assert_eq!(gate_holder_count(), 0);
    }
    if cfg!(feature = "measure") {
        let observed = observed.lock().unwrap();
        assert_eq!(observed.len(), 3);
        assert!(observed[0].starts_with("GET /api/images/12345678-1234-1234-1234-123456789abc "));
        assert!(!observed[0].contains("stage="));
        assert!(observed[1].starts_with("POST /api/posts "));
        assert!(observed[1].contains("s stage=body stage_age="));
        assert!(observed[2].starts_with("PATCH /api/posts/post-id "));
        assert!(!observed[2].contains("stage="));
        for line in observed.iter() {
            assert!(line.ends_with('s'));
            assert!(!line.contains('?'));
            assert!(!line.contains("test-only-secret"));
        }
    }
}

#[tokio::test]
#[ignore = "isolated owner middleware microbenchmark; no database or network"]
async fn compare_owner_dispatch_request_cost() {
    let journal = install_owner().await;
    let app = crate::server::owner_middleware_for_test(
        axum::Router::new().fallback(|| async { StatusCode::OK }),
        true,
    );
    for (name, method, uri) in [
        (
            "image",
            Method::GET,
            "/api/images/12345678-1234-1234-1234-123456789abc?signature=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123&exp=1800000000",
        ),
        ("post", Method::POST, "/api/posts"),
        ("notifications", Method::GET, "/api/notifications"),
    ] {
        for _ in 0..200 {
            let response = app
                .clone()
                .oneshot(request(method.clone(), uri))
                .await
                .unwrap();
            assert_eq!(response.status(), StatusCode::OK);
        }
        for sample in 0..5 {
            let started = Instant::now();
            for _ in 0..3000 {
                let response = app
                    .clone()
                    .oneshot(request(method.clone(), uri))
                    .await
                    .unwrap();
                assert_eq!(response.status(), StatusCode::OK);
                std::hint::black_box(response);
            }
            eprintln!(
                "dispatch_uri case={name} sample={sample} ns={:.2}",
                started.elapsed().as_nanos() as f64 / 3000.0
            );
        }
        assert_eq!(gate_holder_count(), 0);
        assert!(journal.requests.try_write().is_ok());
    }
}
