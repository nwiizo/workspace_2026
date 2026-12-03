use super::tests::{replica_with_session_mode, test_replica};
use super::*;
use tower::ServiceExt;

fn journal() -> Journal {
    let mut journal = Journal::new(
        ["europe".to_owned(), "america".to_owned()],
        HeaderValue::from_static("test-only-not-a-deployment-token-0000"),
    );
    journal.ack_sync = true;
    journal.ack_auth_only = false;
    journal.ack_skip_sessions = false;
    journal
}

#[test]
fn only_all_write_acks_advertise_sequence_reads_and_old_wire_defaults_to_false() {
    let mut journal = journal();
    let batch = journal
        .batch(
            &Cursor::default(),
            false,
            crate::state::replication::empty_snapshot_for_test,
        )
        .unwrap();
    assert!(batch.synchronous_writes);
    let mut old_wire = serde_json::to_value(batch).unwrap();
    old_wire
        .as_object_mut()
        .unwrap()
        .remove("synchronous_writes");
    assert!(
        !serde_json::from_value::<Batch>(old_wire)
            .unwrap()
            .synchronous_writes
    );
    for (sync, auth, sessions) in [
        (false, false, false),
        (true, true, false),
        (true, false, true),
    ] {
        journal.ack_sync = sync;
        journal.ack_auth_only = auth;
        journal.ack_skip_sessions = sessions;
        assert!(
            !journal
                .batch(
                    &Cursor::default(),
                    false,
                    crate::state::replication::empty_snapshot_for_test
                )
                .unwrap()
                .synchronous_writes
        );
    }
}

#[tokio::test(start_paused = true)]
async fn another_users_block_cannot_finish_before_both_replicas_apply_it() {
    let journal = journal();
    let europe = test_replica("http://127.0.0.1:1".to_owned());
    let america = test_replica("http://127.0.0.1:1".to_owned());
    for replica in [&europe, &america] {
        let initial = journal
            .batch(
                &Cursor::default(),
                false,
                crate::state::replication::empty_snapshot_for_test,
            )
            .unwrap();
        replica.receive_batch(0, initial, &mut None).await.unwrap();
    }
    let before = journal.cursor();
    journal.publish(Change::Relationship {
        a: "alice".to_owned(),
        b: "bob".to_owned(),
        friend: false,
        blocked: true,
        a_follows: false,
        b_follows: false,
    });
    let target = journal.cursor();
    let wait = journal.wait_applied(&target);
    tokio::pin!(wait);
    europe
        .receive_batch(
            0,
            journal
                .batch(
                    &before,
                    false,
                    crate::state::replication::empty_snapshot_for_test,
                )
                .unwrap(),
            &mut None,
        )
        .await
        .unwrap();
    assert!(journal.acknowledge("europe", &target));
    assert!(
        tokio::time::timeout(Duration::from_millis(10), &mut wait)
            .await
            .is_err()
    );
    america
        .receive_batch(
            0,
            journal
                .batch(
                    &before,
                    false,
                    crate::state::replication::empty_snapshot_for_test,
                )
                .unwrap(),
            &mut None,
        )
        .await
        .unwrap();
    assert!(journal.acknowledge("america", &target));
    wait.await.unwrap();
    assert!(europe.state.relation("bob", "alice").0);
    assert!(america.state.relation("bob", "alice").0);
}

fn marker(cursor: Cursor, synchronous_writes: bool, filtered: bool) -> Batch {
    Batch {
        from: cursor.seq,
        cursor,
        snapshot: None,
        changes: Vec::new(),
        filtered,
        as_of_micros: None,
        synchronous_writes,
        synchronous_user_auth: false, blob_gc_nonce: None,
    }
}

#[tokio::test]
async fn sequence_freshness_uses_applied_state_and_fails_closed_on_incomplete_or_old_owner() {
    let replica = replica_with_session_mode("http://127.0.0.1:1".to_owned(), true).await;
    // No arrival-time mark exists; an arbitrarily future arrival must not cause a wait.
    assert!(replica.fresh_for(i64::MAX, LINK_TIMEOUT, true).await);
    replica.progress.write().await.received_at = Some(Instant::now() - LINK_TIMEOUT);
    assert!(!replica.fresh_for(0, LINK_TIMEOUT, true).await);
    let cursor = replica.progress.read().await.cursor.clone();
    replica
        .receive_batch(0, marker(cursor.clone(), false, false), &mut None)
        .await
        .unwrap();
    assert!(!replica.fresh_for(0, LINK_TIMEOUT, true).await);
    replica
        .receive_batch(0, marker(cursor.clone(), true, true), &mut None)
        .await
        .unwrap();
    assert!(!replica.fresh_for(0, LINK_TIMEOUT, true).await);
    // Once a filtered delta was seen, an empty full delta cannot repair missing state.
    replica
        .receive_batch(0, marker(cursor.clone(), true, false), &mut None)
        .await
        .unwrap();
    assert!(!replica.fresh_for(0, LINK_TIMEOUT, true).await);
    let mut invalid = marker(cursor, true, false);
    invalid.from += 1;
    assert!(replica.receive_batch(0, invalid, &mut None).await.is_err());
}

#[tokio::test]
async fn a_replaced_session_keeps_the_users_write_barrier() {
    let replica = replica_with_session_mode("http://127.0.0.1:1".to_owned(), true).await;
    replica.recent_writes.lock().unwrap().remember(
        "alice".to_owned(),
        Some(Cursor {
            epoch: "writes".to_owned(),
            seq: 4,
        }),
    );
    replica
        .receive_batch(
            0,
            Batch {
                cursor: Cursor {
                    epoch: "writes".to_owned(),
                    seq: 3,
                },
                from: 2,
                snapshot: None,
                changes: vec![(
                    3,
                    Change::Sessions {
                        user_id: "alice".to_owned(),
                        rows: vec![(
                            hex::encode(sha2::Sha256::digest(b"new-token")),
                            serde_json::from_value(serde_json::json!({
                                "user_id": "alice", "created_at": chrono::Utc::now(),
                            }))
                            .unwrap(),
                        )],
                    },
                )],
                filtered: false,
                as_of_micros: None,
                synchronous_writes: true,
                synchronous_user_auth: false, blob_gc_nonce: None,
            },
            &mut None,
        )
        .await
        .unwrap();
    let mut headers = HeaderMap::new();
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer new-token"),
    );
    assert_eq!(replica.user_write_key(&headers).as_deref(), Some("alice"));
    assert!(!replica.caught_up_for(
        &headers,
        &Cursor {
            epoch: "writes".to_owned(),
            seq: 3
        }
    ));
    assert!(replica.caught_up_for(
        &headers,
        &Cursor {
            epoch: "writes".to_owned(),
            seq: 4
        }
    ));
    headers.insert(
        header::AUTHORIZATION,
        HeaderValue::from_static("Bearer test-token"),
    );
    assert!(!replica.caught_up_for(
        &headers,
        &Cursor {
            epoch: "writes".to_owned(),
            seq: 4
        }
    ));
}

async fn owner_server() -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().fallback(|| async { "owner" });
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (origin, server)
}

fn read_request(token: Option<&str>) -> Request {
    let mut request = Request::builder().uri("/api/me");
    if let Some(token) = token {
        request = request.header(header::AUTHORIZATION, token);
    }
    request.body(Body::empty()).unwrap()
}

#[tokio::test]
async fn sequence_dispatch_uses_user_barrier_and_retries_private_sql_fallback() {
    let (origin, server) = owner_server().await;
    let replica = replica_with_session_mode(origin, true).await;
    let app = axum::Router::new()
        .route("/api/me", axum::routing::get(|| async { "local" }))
        .layer(axum::middleware::from_fn_with_state(
            Some(replica.clone()),
            dispatch,
        ));
    let response = app
        .clone()
        .oneshot(read_request(Some("Bearer test-token")))
        .await
        .unwrap();
    assert_eq!(response.headers()["x-isureal-read"], "replica");
    replica.recent_writes.lock().unwrap().remember(
        "alice".to_owned(),
        Some(Cursor {
            epoch: "writes".to_owned(),
            seq: 3,
        }),
    );
    let response = app
        .clone()
        .oneshot(read_request(Some("Bearer test-token")))
        .await
        .unwrap();
    assert_eq!(response.headers()["x-isureal-read"], "owner");
    replica
        .receive_batch(
            0,
            Batch {
                cursor: Cursor {
                    epoch: "writes".to_owned(),
                    seq: 3,
                },
                from: 2,
                snapshot: None,
                changes: vec![(
                    3,
                    Change::Date(chrono::NaiveDate::from_ymd_opt(2026, 11, 9).unwrap()),
                )],
                filtered: false,
                as_of_micros: None,
                synchronous_writes: true,
                synchronous_user_auth: false, blob_gc_nonce: None,
            },
            &mut None,
        )
        .await
        .unwrap();
    let response = app
        .clone()
        .oneshot(read_request(Some("Bearer test-token")))
        .await
        .unwrap();
    assert_eq!(response.headers()["x-isureal-read"], "replica");
    for token in [None, Some("Bearer unknown")] {
        let response = app.clone().oneshot(read_request(token)).await.unwrap();
        assert_eq!(response.headers()["x-isureal-read"], "owner");
    }
    let app = axum::Router::new()
        .route(
            "/api/me",
            axum::routing::get(|| async { Error::ReadFromOwner }),
        )
        .layer(axum::middleware::from_fn_with_state(
            Some(replica),
            dispatch,
        ));
    let response = app
        .oneshot(read_request(Some("Bearer test-token")))
        .await
        .unwrap();
    assert_eq!(response.headers()["x-isureal-read"], "owner");
    assert!(
        response
            .extensions()
            .get::<crate::api_error::ReadFromOwner>()
            .is_none()
    );
    assert_eq!(to_bytes(response.into_body(), 100).await.unwrap(), "owner");
    server.abort();
    let _ = server.await;
}

// Run alone with ISUREAL_REPLICA_LOCAL=seq. The lazy DB points at a closed port:
// every guarded handler must return the private retry marker without touching it.
#[tokio::test]
#[ignore = "run alone with ISUREAL_REPLICA_LOCAL=seq or all"]
async fn seq_mode_handlers_never_fall_back_to_initial_database() {
    use crate::bind::Bind;
    use crate::context::HandlerContext;
    use axum::extract::{Extension, State};

    assert!(*FULL_READS);
    assert!(!local_sessions());
    let db = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(20))
        .connect_lazy("postgres://test-only@127.0.0.1:1/unused")
        .unwrap();
    let context = Arc::new(HandlerContext {
        db: db.clone(),
        config: crate::config::Config {
            region: "europe".to_owned(),
            db_host: String::new(),
            db_port: String::new(),
            db_user: String::new(),
            db_password: String::new(),
            db_name: String::new(),
            log_level: "error".to_owned(),
        },
        ip_bans: crate::ip_ban_store::IpBanList::default(),
        window_version: watch::channel(0).1,
    });
    let session = crate::session::Session {
        user_id: "alice".to_owned(),
        region: "europe".to_owned(),
        token: String::new(),
        token_hash: String::new(),
        created_at: chrono::Utc::now(),
    };
    async fn retry(future: impl std::future::Future<Output = Result<Response, Error>>) {
        let result = tokio::time::timeout(Duration::from_millis(200), future)
            .await
            .unwrap();
        assert!(
            matches!(result, Err(Error::ReadFromOwner)),
            "unexpected result: {result:?}"
        );
    }
    retry(crate::post_api::get_post_handler(
        State(context.clone()),
        Extension(session.clone()),
        Bind(crate::post_api::GetPostRequest {
            post_id: "deleted".to_owned(),
        }),
    ))
    .await;
    retry(crate::post_api::get_my_current_post_handler(
        State(context.clone()),
        Extension(session.clone()),
    ))
    .await;
    retry(
        crate::posting_window_api::get_current_posting_window_handler(
            State(context.clone()),
            Extension(session.clone()),
        ),
    )
    .await;
    retry(crate::feed_api::get_feed_handler(
        State(context.clone()),
        Extension(session.clone()),
        Bind(crate::feed_api::GetFeedRequest {
            feed: "friends".to_owned(),
            ..Default::default()
        }),
    ))
    .await;
    retry(crate::interaction_api::comment::get_comments_handler(
        State(context.clone()),
        Extension(session.clone()),
        Bind(crate::interaction_api::comment::GetCommentsRequest {
            post_id: "deleted".to_owned(),
            ..Default::default()
        }),
    ))
    .await;
    retry(crate::interaction_api::realmoji::get_real_mojis_handler(
        State(context.clone()),
        Extension(session.clone()),
        Bind(crate::interaction_api::realmoji::GetRealMojisRequest {
            post_id: "deleted".to_owned(),
            ..Default::default()
        }),
    ))
    .await;
    retry(crate::user_api::get_me_handler(
        State(context.clone()),
        Some(Extension(session.clone())),
    ))
    .await;
    retry(crate::user_read_api::get_user_handler(
        State(context.clone()),
        Extension(session.clone()),
        Bind(crate::user_read_api::GetUserRequest {
            user_id: "bob".to_owned(),
        }),
    ))
    .await;
    retry(crate::user_read_api::search_users_handler(
        State(context.clone()),
        Extension(session.clone()),
        Bind(crate::user_read_api::SearchUsersRequest {
            q: "bob".to_owned(),
            ..Default::default()
        }),
    ))
    .await;

    // A valid but empty replicated snapshot must not resurrect deleted posts from SQL.
    let state = crate::state::replication::enable_replica(db).await;
    state
        .apply_replication(
            &Cursor::default(),
            Batch {
                cursor: Cursor {
                    epoch: "initial".to_owned(),
                    seq: 0,
                },
                from: 0,
                snapshot: Some(crate::state::replication::empty_snapshot_for_test()),
                changes: Vec::new(),
                filtered: false,
                as_of_micros: None,
                synchronous_writes: true,
                synchronous_user_auth: false, blob_gc_nonce: None,
            },
        )
        .unwrap();
    retry(crate::post_api::get_post_handler(
        State(context),
        Extension(session),
        Bind(crate::post_api::GetPostRequest {
            post_id: "deleted".to_owned(),
        }),
    ))
    .await;
}
