//! N1′（T2）：持ち主の asia の待受（N1Hold の印つき）の成功の書き込みだけ、処理の後 H まで応答を返さない
use super::*;
use tokio::time::Instant;
use tower::ServiceExt;

const HOLD: Duration = Duration::from_millis(45);

#[tokio::test(start_paused = true)]
#[ignore = "isolated process: installs the owner journal"]
async fn only_successful_journal_writes_on_the_held_listener_wait_for_h() {
    let mut journal = Journal::new(
        ["europe", "america"].map(str::to_owned),
        HeaderValue::from_static("test-only-n1-hold-integration-00000"),
    );
    journal.ack_sync = false;
    journal.ack_auth_only = false;
    let journal = Arc::new(journal);
    crate::state::replication::install_test_owner(journal.clone()).await;
    let publish = journal.clone();
    // "/noop" は差分を出さない書き込み、"/bad" は 400
    let handler = move |req: Request| {
        let journal = publish.clone();
        async move {
            let path = req.uri().path();
            if path.ends_with("/bad") {
                return StatusCode::BAD_REQUEST;
            }
            if req.method() != Method::GET && !path.ends_with("/noop") {
                journal.publish(Change::User { id: "asia-user".to_owned(), user: None });
            }
            StatusCode::CREATED
        }
    };
    let dispatched = axum::Router::new()
        .fallback(handler)
        .layer(axum::middleware::from_fn_with_state(None::<Arc<Replica>>, dispatch));
    let held = dispatched.clone().layer(axum::Extension(N1Hold(HOLD)));
    let elapsed = |app: axum::Router, method: Method, uri: &'static str| async move {
        let started = Instant::now();
        let response = app
            .oneshot(Request::builder().method(method).uri(uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        (response.status(), started.elapsed())
    };

    assert_eq!(elapsed(held.clone(), Method::POST, "/api/posts").await, (StatusCode::CREATED, HOLD));
    assert_eq!(elapsed(held.clone(), Method::PATCH, "/api/me").await, (StatusCode::CREATED, HOLD));
    assert_eq!(elapsed(held.clone(), Method::GET, "/api/me").await, (StatusCode::CREATED, Duration::ZERO));
    assert_eq!(
        elapsed(held.clone(), Method::POST, "/api/auth/login").await,
        (StatusCode::CREATED, Duration::ZERO),
        "sessions are regional authority, not edge-local reads"
    );
    assert_eq!(
        elapsed(held.clone(), Method::POST, "/api/posts/bad").await,
        (StatusCode::BAD_REQUEST, Duration::ZERO)
    );
    assert_eq!(
        elapsed(held.clone(), Method::POST, "/api/friend-requests/noop").await,
        (StatusCode::CREATED, Duration::ZERO),
        "a write without a journal change is invisible to edges"
    );
    assert_eq!(
        elapsed(dispatched, Method::POST, "/api/posts").await,
        (StatusCode::CREATED, Duration::ZERO),
        "edge relays (europe/america listeners) are not held"
    );
}
