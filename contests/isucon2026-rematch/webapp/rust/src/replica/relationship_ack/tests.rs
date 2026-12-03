    use super::*;
    use crate::replica::{Change, Journal};
    use axum::http::HeaderValue;
    use std::time::Duration;

    fn journal() -> Journal {
        let mut journal = Journal::new(
            ["eu", "us", "asia2", "unknown"].map(str::to_owned),
            HeaderValue::from_static("test-only-relationship-ack-0000000"),
        );
        journal.regions = [("eu", "europe"), ("us", "america"), ("asia2", "asia")]
            .into_iter()
            .map(|(a, b)| (a.to_owned(), b.to_owned()))
            .collect();
        let initial = journal.cursor();
        for name in ["eu", "us", "asia2", "unknown"] {
            assert!(journal.acknowledge(name, &initial));
        }
        journal
    }

    fn change() -> Change {
        Change::Relationship {
            a: "a".to_owned(),
            b: "b".to_owned(),
            friend: true,
            blocked: false,
            a_follows: false,
            b_follows: false,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn relationship_ack_waits_for_affected_and_unknown_replicas() {
        let journal = journal();
        journal.publish(change());
        let target = journal.cursor();
        let mut scope = RelationshipAck::ASIA;
        scope.include(Some("europe"));
        let wait = journal.wait_applied_scope(&target, Some(scope), true);
        tokio::pin!(wait);
        for name in ["asia2", "unknown", "eu"] {
            assert!(
                tokio::time::timeout(Duration::from_millis(10), &mut wait)
                    .await
                    .is_err()
            );
            assert!(journal.acknowledge(name, &target));
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut wait)
                .await
                .unwrap()
                .is_ok()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(10), journal.wait_applied(&target))
                .await
                .is_err()
        );
        journal.reset();
        assert!(
            journal
                .wait_applied_scope(&target, Some(scope), true)
                .await
                .is_err()
        );
        journal.disable();
        assert!(
            journal
                .wait_applied_scope(&journal.cursor(), Some(scope), true)
                .await
                .is_err()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn relationship_ack_cannot_forget_readers_after_removal_or_move() {
        for change in [
            Change::User {
                id: "moved".to_owned(),
                user: None,
            },
            change(),
        ] {
            let journal = journal();
            if matches!(change, Change::User { .. }) {
                journal.publish(change);
            } else {
                journal.publish_with_audience_barrier(change, true);
            }
            let barrier = journal.cursor();
            journal.publish(self::change());
            let target = journal.cursor();
            for name in ["asia2", "unknown"] {
                assert!(journal.acknowledge(name, &target));
            }
            let wait = journal.wait_applied_scope(&target, Some(RelationshipAck::ASIA), true);
            tokio::pin!(wait);
            for name in ["eu", "us"] {
                assert!(
                    tokio::time::timeout(Duration::from_millis(10), &mut wait)
                        .await
                        .is_err()
                );
                assert!(journal.acknowledge(name, &barrier));
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(10), &mut wait)
                    .await
                    .unwrap()
                    .is_ok()
            );
        }
    }

    #[tokio::test]
    #[ignore = "run alone with an isolated owner session log and regional owner settings"]
    async fn relationship_ack_dispatch_skips_unrelated_writes_but_preserves_global_acks() {
        use crate::replica::{Replica, dispatch};
        use axum::{
            body::Body,
            http::{Method, Request, StatusCode},
            response::IntoResponse,
        };
        use std::sync::Arc;
        use tower::ServiceExt;

        crate::regional_session::init_owner().await.unwrap();
        assert!(crate::regional_session::owner_configured());
        let journal = Arc::new(journal());
        crate::state::replication::install_test_owner(journal.clone()).await;
        let publish = journal.clone();
        let app = axum::Router::new()
            .fallback(move |request: Request<Body>| {
                let journal = publish.clone();
                async move {
                    if request.uri().path() == "/api/initialize" {
                        journal.reset();
                    }
                    // For pending requests, this is a different request's concurrent change.
                    journal.publish(change());
                    let scope = match request.uri().path() {
                        "/api/friend-requests/pending" | "/api/friend-requests/reject" => {
                            Some(RelationshipAck::UNCHANGED)
                        }
                        "/api/friend-requests/accept" => Some(RelationshipAck::ASIA),
                        "/api/initialize" => Some(RelationshipAck::UNCHANGED), // cannot bypass initialize
                        _ => None,
                    };
                    response(StatusCode::OK.into_response(), scope)
                }
            })
            .layer(axum::middleware::from_fn_with_state(
                None::<Arc<Replica>>,
                dispatch,
            ));
        for path in [
            "/api/friend-requests/pending",
            "/api/friend-requests/reject",
            "/api/friend-requests/accept",
            "/api/posts",
            "/api/initialize",
        ] {
            let response = app.clone().oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(path)
                    .header("x-isureal-relationship-ack", "unchanged")
                    .body(Body::empty())
                    .unwrap(),
            );
            tokio::pin!(response);
            if path.ends_with("pending") || path.ends_with("reject") {
                assert_eq!(
                    tokio::time::timeout(Duration::from_millis(100), &mut response)
                        .await
                        .unwrap()
                        .unwrap()
                        .status(),
                    StatusCode::OK
                );
                continue;
            }
            assert!(
                tokio::time::timeout(Duration::from_millis(10), &mut response)
                    .await
                    .is_err()
            );
            let target = journal.cursor();
            for name in ["asia2", "unknown"] {
                assert!(journal.acknowledge(name, &target));
            }
            if path != "/api/friend-requests/accept" {
                assert!(
                    tokio::time::timeout(Duration::from_millis(10), &mut response)
                        .await
                        .is_err()
                );
                for name in ["eu", "us"] {
                    assert!(journal.acknowledge(name, &target));
                }
            }
            assert_eq!(
                tokio::time::timeout(Duration::from_millis(100), &mut response)
                    .await
                    .unwrap()
                    .unwrap()
                    .status(),
                StatusCode::OK
            );
        }
        journal.disable();
        let response = app
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/api/friend-requests/pending")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    }
