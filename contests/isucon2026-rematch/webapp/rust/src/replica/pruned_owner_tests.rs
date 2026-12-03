use super::*;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tower::ServiceExt;

#[tokio::test(start_paused = true)]
#[ignore = "run alone: installs the process-wide owner and exercises the full middleware chain"]
async fn pruning_preserves_owner_cursor_strict_acks_and_journal_failure() {
    let mut journal = Journal::new(
        ["europe".to_owned(), "america".to_owned()],
        HeaderValue::from_static("test-only-pruned-owner-journal-0000"),
    );
    journal.ack_sync = false;
    journal.ack_auth_only = true;
    journal.ack_skip_sessions = false;
    let journal = Arc::new(journal);
    crate::state::replication::install_test_owner(journal.clone()).await;

    for prune in [true, false] {
        journal.reset();
        let calls = Arc::new(AtomicUsize::new(0));
        let fail_in_handler = Arc::new(AtomicBool::new(false));
        let handler_journal = journal.clone();
        let handler_calls = calls.clone();
        let handler_fail = fail_in_handler.clone();
        let route = axum::Router::new().fallback(move || {
            let journal = handler_journal.clone();
            let calls = handler_calls.clone();
            let fail = handler_fail.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                journal.publish(Change::Date(
                    chrono::NaiveDate::from_ymd_opt(2026, 11, 10).unwrap(),
                ));
                if fail.load(Ordering::SeqCst) {
                    journal.disable();
                }
                StatusCode::CREATED
            }
        });
        // Replica=None is the production owner case, not an inactive layer.
        let app = crate::server::owner_middleware_for_test(route, prune);
        let request = |method: Method, path: &str| {
            Request::builder()
                .method(method)
                .uri(path)
                .header("X-Client-IP", "203.0.113.9")
                .body(Body::empty())
                .unwrap()
        };

        let response = app
            .clone()
            .oneshot(request(Method::POST, "/api/posts"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CREATED);
        let cursor = journal.cursor();
        assert_eq!(
            response
                .headers()
                .get("x-isureal-state-epoch")
                .and_then(|v| v.to_str().ok()),
            Some(cursor.epoch.as_str()),
            "owner cursor missing with prune={prune}"
        );
        assert_eq!(
            response
                .headers()
                .get("x-isureal-state-seq")
                .and_then(|v| v.to_str().ok()),
            Some(cursor.seq.to_string().as_str())
        );

        // Profile changes require both replicas, even with ACK=auth.
        let response = app.clone().oneshot(request(Method::PATCH, "/api/me"));
        tokio::pin!(response);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut response)
                .await
                .is_err(),
            "strict mutation returned before ACK with prune={prune}"
        );
        assert!(
            journal.requests.try_write().is_err(),
            "initialize must wait for the in-flight mutation"
        );
        let target = journal.cursor();
        assert!(target.seq > cursor.seq);
        assert!(journal.acknowledge("europe", &target));
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut response)
                .await
                .is_err(),
            "one ACK was insufficient with prune={prune}"
        );
        assert!(journal.acknowledge("america", &target));
        assert_eq!(response.await.unwrap().status(), StatusCode::CREATED);
        assert!(journal.requests.try_write().is_ok());

        // No ACK for the next sequence: a timeout must not acknowledge success.
        let response = app
            .clone()
            .oneshot(request(Method::PATCH, "/api/me"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

        journal.disable();
        let before = calls.load(Ordering::SeqCst);
        let response = app
            .clone()
            .oneshot(request(Method::POST, "/api/posts"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            before,
            "unhealthy journal must reject before the handler"
        );

        journal.reset();
        fail_in_handler.store(true, Ordering::SeqCst);
        let response = app
            .oneshot(request(Method::POST, "/api/posts"))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            before + 1,
            "journal failure during the handler must also reject success"
        );
    }
}
