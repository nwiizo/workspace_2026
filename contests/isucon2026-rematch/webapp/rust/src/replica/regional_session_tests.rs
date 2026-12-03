use super::*;
use tower::ServiceExt;

#[test]
fn regional_auth_never_guesses_revocation_scope_from_owner_tokens() {
    let mut headers = HeaderMap::new();
    headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer unknown-at-owner"));
    for (method, path) in [
        (Method::POST, "/api/me/account-deletion"),
        (Method::PUT, "/api/admin/users/moved-user/certification"),
        (Method::PATCH, "/api/me"),
    ] {
        let wait = auth_wait(&method, path, &headers, true).unwrap();
        assert!(wait.strict && matches!(wait.scope, WaitScope::All), "{path}");
    }
    assert!(auth_wait(&Method::POST, "/api/friend-requests", &headers, true).is_none());
}

#[tokio::test(start_paused = true)]
#[ignore = "isolated process: regional owner settings with ACK=auth and a test session log"]
async fn regional_auth_dispatch_requires_user_and_initialize_acks_only() {
    crate::regional_session::init_owner().await.unwrap();
    assert!(crate::regional_session::owner_configured());
    let mut journal = Journal::new(
        ["europe", "america"].map(str::to_owned),
        HeaderValue::from_static("test-only-regional-integration-0000"),
    );
    journal.ack_sync = true;
    journal.ack_auth_only = true;
    journal.ack_skip_sessions = false;
    let journal = Arc::new(journal);
    let wire = journal.batch(&Cursor::default(), false,
        crate::state::replication::empty_snapshot_for_test).unwrap();
    assert!(wire.synchronous_user_auth && !wire.synchronous_writes);
    let mut old_wire = serde_json::to_value(wire).unwrap();
    old_wire.as_object_mut().unwrap().remove("synchronous_user_auth");
    assert!(!serde_json::from_value::<Batch>(old_wire).unwrap().synchronous_user_auth);
    let state = crate::state::replication::install_test_owner(journal.clone()).await;
    state.record_registered_user(crate::user::User {
        id: "asia-user".to_owned(), username: "asia-user".to_owned(),
        region: "asia".to_owned(), status: "active".to_owned(),
        ..Default::default()
    }).await;
    state.mirror_session_record(crate::session_log::Record::Login {
        user_id: "asia-user".to_owned(),
        token_hash: hex::encode(sha2::Sha256::digest(b"asia-token")),
        created_at: chrono::Utc::now(),
    });
    let publish = journal.clone();
    let app = axum::Router::new().fallback(move |req: Request| {
        let journal = publish.clone();
        async move {
            if req.uri().path() == "/api/initialize" { journal.reset(); }
            journal.publish(Change::User { id: "alice".to_owned(), user: None });
            StatusCode::OK
        }
    }).layer(axum::middleware::from_fn_with_state(None::<Arc<Replica>>, dispatch));
    for (method, path, must_wait) in [
        (Method::POST, "/api/auth/login", false),
        (Method::POST, "/api/auth/logout", false),
        (Method::POST, "/api/posts", true),
        (Method::POST, "/api/friend-requests", false),
        (Method::POST, "/api/me/account-deletion", true),
        (Method::PUT, "/api/admin/users/moved-user/certification", true),
        (Method::PATCH, "/api/me", true),
        (Method::POST, "/api/initialize", true),
    ] {
        let token = if path.starts_with("/api/auth/") { "Bearer asia-token" }
            else { "Bearer unknown-at-owner" };
        let response = app.clone().oneshot(Request::builder().method(method).uri(path)
            .header(header::AUTHORIZATION, token)
            .body(Body::empty()).unwrap());
        tokio::pin!(response);
        if must_wait {
            let initial_wait = if path == "/api/initialize" { Duration::from_secs(7) }
                else { Duration::from_millis(10) };
            assert!(tokio::time::timeout(initial_wait, &mut response).await.is_err(), "{path}");
            let cursor = journal.cursor();
            journal.acknowledge("europe", &cursor);
            assert!(tokio::time::timeout(Duration::from_millis(10), &mut response).await.is_err(), "{path}");
            journal.acknowledge("america", &cursor);
        }
        assert_eq!(tokio::time::timeout(Duration::from_millis(10), &mut response)
            .await.unwrap().unwrap().status(), StatusCode::OK, "{path}");
    }
    // No ACK arrives for the next dataset. Returning 200 could revive old tokens.
    let response = app.oneshot(Request::builder().method(Method::POST).uri("/api/initialize")
        .body(Body::empty()).unwrap()).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test(start_paused = true)]
#[ignore = "run alone: installs an owner in the process-wide state cell"]
async fn owner_session_dispatch_keeps_non_session_writes_and_initialize_synchronous() {
    let mut journal = Journal::new(
        ["europe", "america", "asia2"].map(str::to_owned),
        HeaderValue::from_static("test-only-owner-session-dispatch-0000"),
    );
    journal.ack_sync = true;
    journal.ack_auth_only = false;
    journal.ack_skip_sessions = false;
    journal.regions = [
        ("europe", "europe"),
        ("america", "america"),
        ("asia2", "asia"),
    ]
    .into_iter()
    .map(|(name, region)| (name.to_owned(), region.to_owned()))
    .collect();
    let journal = Arc::new(journal);
    crate::state::replication::install_test_owner(journal.clone()).await;
    let publish = journal.clone();
    let handler = move |request: Request| {
        let journal = publish.clone();
        async move {
            if request.uri().path() == "/api/initialize" {
                journal.reset();
            }
            journal.publish(Change::Sessions {
                user_id: "alice".to_owned(),
                rows: Vec::new(),
            });
            let response = StatusCode::OK.into_response();
            if request.uri().path() == "/api/posts" {
                response
            } else {
                crate::regional_session::owner_response(response)
            }
        }
    };
    let app = axum::Router::new()
        .route("/api/auth/login", axum::routing::post(handler.clone()))
        .route("/api/auth/logout", axum::routing::post(handler.clone()))
        .route("/api/initialize", axum::routing::post(handler.clone()))
        .route("/api/posts", axum::routing::post(handler))
        .layer(axum::middleware::from_fn_with_state(
            None::<Arc<Replica>>,
            dispatch,
        ));
    for path in [
        "/api/auth/login",
        "/api/auth/logout",
        "/api/posts",
        "/api/initialize",
    ] {
        let response = app.clone().oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(path)
                .header("x-isureal-owner-session", "1") // cannot forge the private response extension
                .body(Body::empty())
                .unwrap(),
        );
        tokio::pin!(response);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), &mut response)
                .await
                .is_err(), "{path} must wait for its acknowledgement scope"
        );
        let target = journal.cursor();
        assert!(journal.acknowledge("asia2", &target));
        if path == "/api/posts" || path == "/api/initialize" {
            assert!(
                tokio::time::timeout(Duration::from_millis(10), &mut response)
                    .await
                    .is_err()
            );
            assert!(journal.acknowledge("europe", &target));
            assert!(
                tokio::time::timeout(Duration::from_millis(10), &mut response)
                    .await
                    .is_err()
            );
            assert!(journal.acknowledge("america", &target));
        }
        assert_eq!(
            tokio::time::timeout(Duration::from_millis(10), &mut response)
                .await
                .expect("session responses only need the Asia ACK")
                .unwrap()
                .status(),
            StatusCode::OK
        );
    }
}

#[tokio::test(start_paused = true)]
async fn owner_session_ack_excludes_only_regional_authorities() {
    let mut journal = Journal::new(
        ["eu", "us", "asia2", "unknown"].map(str::to_owned),
        HeaderValue::from_static("test-only-owner-session-ack-0000"),
    );
    journal.regions = [("eu", "europe"), ("us", "america"), ("asia2", "asia")]
        .into_iter()
        .map(|(name, region)| (name.to_owned(), region.to_owned()))
        .collect();
    let target = journal.cursor();
    assert!(journal.acknowledge("asia2", &target));
    assert!(
        tokio::time::timeout(
            Duration::from_millis(10),
            journal.wait_owner_session(&target)
        )
        .await
        .is_err()
    );
    assert!(journal.acknowledge("unknown", &target));
    assert!(
        tokio::time::timeout(
            Duration::from_millis(10),
            journal.wait_owner_session(&target)
        )
        .await
        .expect("EU/US cannot authenticate Asia sessions locally")
        .is_ok()
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(10), journal.wait_applied(&target))
            .await
            .is_err(),
        "non-session writes still wait for every replica"
    );
    journal.reset();
    assert!(journal.wait_owner_session(&target).await.is_err());
    journal.disable();
    assert!(journal.wait_owner_session(&journal.cursor()).await.is_err());
}

#[tokio::test]
async fn replicas_without_authority_relay_foreign_authority_tokens() {
    let replica = super::tests::test_replica("http://127.0.0.1:1".to_owned());
    let state = replica.state.clone();
    state
        .record_registered_user(crate::user::User {
            id: "moved-asia".to_owned(),
            username: "moved-asia".to_owned(),
            status: "active".to_owned(),
            region: "europe".to_owned(),
            ..crate::user::User::default()
        })
        .await;
    state.mirror_session_record(crate::session_log::Record::Authority {
        user_id: "moved-asia".to_owned(),
        region: "asia".to_owned(),
    });
    state.mirror_session_record(crate::session_log::Record::Login {
        user_id: "moved-asia".to_owned(),
        token_hash: "old-asia-token".to_owned(),
        created_at: chrono::Utc::now(),
    });
    replica
        .receive_batch(
            0,
            snapshot(
                &state,
                Some("a099349d-a6a0-4aaa-9bab-333ce9f24ea0"),
                "initial",
            ),
            &mut None,
        )
        .await
        .unwrap();
    assert!(
        replica.known_session("old-asia-token").is_none(),
        "an EU replica without its authority log must relay, even after the user moved to EU"
    );
    let mut asia = super::tests::test_replica("http://127.0.0.1:1".to_owned());
    let config = Arc::get_mut(&mut asia).unwrap();
    config.region = "asia".to_owned();
    config.state = state.clone();
    assert!(asia.known_session("old-asia-token").is_some());
    state
        .record_registered_user(crate::user::User {
            id: "moved-eu".to_owned(),
            username: "moved-eu".to_owned(),
            status: "active".to_owned(),
            region: "asia".to_owned(),
            ..crate::user::User::default()
        })
        .await;
    state.mirror_session_record(crate::session_log::Record::Authority {
        user_id: "moved-eu".to_owned(),
        region: "europe".to_owned(),
    });
    state.mirror_session_record(crate::session_log::Record::Login {
        user_id: "moved-eu".to_owned(),
        token_hash: "old-eu-token".to_owned(),
        created_at: chrono::Utc::now(),
    });
    assert!(
        asia.known_session("old-eu-token").is_none(),
        "Asia replicas must not authenticate a stale copy of EU-owned sessions"
    );
}

fn snapshot(state: &OwnerState, generation: Option<&str>, epoch: &str) -> Batch {
    let fresh_reads = *FULL_READS && !*SEQ_READS && FRESH_WAIT.is_some();
    Batch {
        cursor: Cursor {
            epoch: epoch.to_owned(),
            seq: 0,
        },
        from: 0,
        snapshot: Some(crate::state::replication::session_snapshot_for_test(
            state,
            generation.map(str::to_owned),
        )),
        changes: Vec::new(),
        filtered: false,
        as_of_micros: fresh_reads.then(|| chrono::Utc::now().timestamp_micros()),
        synchronous_writes: !fresh_reads,
        synchronous_user_auth: fresh_reads, blob_gc_nonce: None,
    }
}

#[tokio::test(start_paused = true)]
#[ignore = "run alone: installs an owner in the process-wide state cell"]
async fn initialize_waits_for_new_epoch_even_at_zero_sequence_and_rejects_failed_reload() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let mut journal = Journal::new(
        ["europe".to_owned(), "america".to_owned()],
        HeaderValue::from_static("test-only-initialize-barrier-0000"),
    );
    journal.ack_sync = true;
    journal.ack_auth_only = false;
    journal.ack_skip_sessions = false;
    let journal = Arc::new(journal);
    crate::state::replication::install_test_owner(journal.clone()).await;
    let fail = Arc::new(AtomicBool::new(false));
    let handler_journal = journal.clone();
    let handler_fail = fail.clone();
    let app = axum::Router::new()
        .route(
            "/api/initialize",
            axum::routing::post(move || {
                let journal = handler_journal.clone();
                let fail = handler_fail.clone();
                async move {
                    if fail.load(Ordering::SeqCst) {
                        journal.disable();
                    } else {
                        journal.reset();
                    }
                    StatusCode::OK
                }
            }),
        )
        .layer(axum::middleware::from_fn_with_state(
            None::<Arc<Replica>>,
            dispatch,
        ));
    let old = journal.cursor();
    let request = || {
        Request::builder()
            .method(Method::POST)
            .uri("/api/initialize")
            .body(Body::empty())
            .unwrap()
    };
    let response = app.clone().oneshot(request());
    tokio::pin!(response);
    assert!(
        tokio::time::timeout(Duration::from_millis(10), &mut response)
            .await
            .is_err()
    );
    let target = journal.cursor();
    assert_eq!(old.seq, 0);
    assert_eq!(target.seq, 0);
    assert_ne!(old.epoch, target.epoch);
    assert!(journal.acknowledge("europe", &target));
    assert!(
        tokio::time::timeout(Duration::from_millis(10), &mut response)
            .await
            .is_err()
    );
    assert!(journal.acknowledge("america", &target));
    assert_eq!(response.await.unwrap().status(), StatusCode::OK);
    fail.store(true, Ordering::SeqCst);
    assert_eq!(
        app.oneshot(request()).await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
#[ignore = "run alone with seq mode, test replication token, and an isolated authority log"]
async fn regional_session_public_handlers_and_snapshot_acks_preserve_authentication() {
    use crate::context::HandlerContext;
    use std::sync::atomic::{AtomicUsize, Ordering};
    let fresh_reads = *FULL_READS && !*SEQ_READS && FRESH_WAIT.is_some();
    assert!(*SEQ_READS || fresh_reads);
    let path = std::path::PathBuf::from(std::env::var_os("ISUREAL_SESSION_AUTHORITY_LOG").unwrap());
    assert!(
        path.parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy()
            .starts_with("regional-session-test-")
    );
    assert_eq!(
        std::env::var("ISUREAL_REPLICATION_TOKEN").unwrap(),
        "test-only-regional-integration-0000"
    );
    let db = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(20))
        .connect_lazy("postgres://test-only@127.0.0.1:1/unused")
        .unwrap();
    let state = Arc::clone(enable_replica(db.clone()).await);
    state
        .record_registered_user(crate::user::User {
            id: "alice".to_owned(),
            username: "alice".to_owned(),
            status: "active".to_owned(),
            region: "europe".to_owned(),
            secret_key_hash: hex::encode(sha2::Sha256::digest(b"correct-key")),
            ..crate::user::User::default()
        })
        .await;
    state.mirror_session_record(crate::session_log::Record::Login {
        user_id: "alice".to_owned(),
        token_hash: hex::encode(sha2::Sha256::digest(b"initial-token")),
        created_at: chrono::Utc::now(),
    });
    crate::regional_session::init_local("europe").await.unwrap();
    let acks = Arc::new(AtomicUsize::new(0));
    let ack_counter = acks.clone();
    let ack_path = path.clone();
    let owner = axum::Router::new()
        .route(
            "/_internal/state/ack",
            axum::routing::get(move || {
                let count = ack_counter.clone();
                let path = ack_path.clone();
                async move {
                    // ACK cannot precede the regional reset's durable generation or the
                    // application of the matching snapshot.
                    assert!(crate::regional_session::local_ready());
                    let generation = raw_owner().unwrap().session_generation().unwrap();
                    assert!(
                        std::fs::read_to_string(path)
                            .unwrap()
                            .contains(&format!("G\t{generation}\n"))
                    );
                    count.fetch_add(1, Ordering::SeqCst);
                    StatusCode::NO_CONTENT
                }
            }),
        )
        .fallback(|req: Request| async move {
            let hash = req
                .headers()
                .get(header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .map(|v| hex::encode(sha2::Sha256::digest(v.as_bytes())));
            let state = raw_owner().unwrap();
            let status = match hash.and_then(|hash| crate::regional_session::local_session(state, &hash)) {
                Some(Ok(Some(_))) => StatusCode::OK,
                Some(Ok(None)) => StatusCode::UNAUTHORIZED,
                _ => StatusCode::SERVICE_UNAVAILABLE,
            };
            // The four mocked owner calls below do not mutate state, but must
            // supply the cursor a real owner response carries for seq reads.
            let mut response = status.into_response();
            response.headers_mut().insert("x-isureal-state-epoch", HeaderValue::from_static("initial"));
            response.headers_mut().insert("x-isureal-state-seq", HeaderValue::from_static("0"));
            response
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, owner).await.unwrap();
    });
    let mut replica = super::tests::test_replica(origin);
    {
        let replica = Arc::get_mut(&mut replica).unwrap();
        replica.state = state.clone();
        replica.seq_reads = *SEQ_READS;
    }
    let generation = uuid::Uuid::new_v4().to_string();
    replica
        .receive_batch(0, snapshot(&state, Some(&generation), "initial"), &mut None)
        .await
        .unwrap();
    let marks = fresh_reads.then(|| {
        let replica = replica.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(5)).await;
                let cursor = replica.progress.read().await.cursor.clone();
                let batch = Batch {
                    from: cursor.seq,
                    cursor,
                    snapshot: None,
                    changes: Vec::new(),
                    filtered: false,
                    as_of_micros: Some(chrono::Utc::now().timestamp_micros()),
                    synchronous_writes: false,
                    synchronous_user_auth: true, blob_gc_nonce: None,
                };
                replica.receive_batch(replica.follow_generation.load(Ordering::Acquire), batch, &mut None)
                    .await.unwrap();
            }
        })
    });
    let context = Arc::new(HandlerContext {
        db,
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
    let session = axum::middleware::from_fn_with_state(
        (context.clone(), true),
        crate::session::session_middleware,
    );
    let auth_app = axum::Router::new()
        .route(
            "/api/me",
            axum::routing::get(crate::user_api::get_me_handler).route_layer(session.clone()),
        )
        .with_state(context.clone());
    let app = axum::Router::new()
        .route(
            "/api/auth/login",
            axum::routing::post(crate::user_api::login_handler),
        )
        .route(
            "/api/auth/logout",
            axum::routing::post(crate::user_api::logout_handler).route_layer(session.clone()),
        )
        .route(
            "/api/me",
            axum::routing::get(crate::user_api::get_me_handler).route_layer(session),
        )
        .with_state(context)
        .layer(axum::middleware::from_fn_with_state(
            Some(replica.clone()),
            dispatch,
        ));

    async fn login(app: &axum::Router) -> String {
        let request = Request::builder()
            .method(Method::POST)
            .uri("/api/auth/login")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                r#"{"username":"alice","secretKey":"correct-key"}"#,
            ))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = to_bytes(response.into_body(), 4096).await.unwrap();
        serde_json::from_slice::<serde_json::Value>(&bytes).unwrap()["token"]
            .as_str()
            .unwrap()
            .to_owned()
    }
    async fn request(app: &axum::Router, path: &str, method: Method, token: &str) -> Response {
        app.clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header(header::AUTHORIZATION, format!("Bearer {token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
    }
    async fn local_me(app: &axum::Router, token: &str) {
        let response = request(app, "/api/me", Method::GET, token).await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()["x-isureal-read"], "replica");
    }
    async fn ack_count(count: &AtomicUsize, expected: usize) {
        tokio::time::timeout(Duration::from_secs(1), async {
            while count.load(Ordering::SeqCst) < expected {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
    }

    ack_count(&acks, 1).await;
    let first = login(&app).await;
    local_me(&app, &first).await;
    // These are the four immediate-after-login routes that used to reject an
    // edge-issued token before its asynchronous import reached the owner.
    for (method, path) in [
        (Method::PUT, "/api/me/profile-image"),
        (Method::POST, "/api/posts"),
        (Method::GET, "/api/notifications"),
        (Method::PATCH, "/api/me"),
    ] {
        let response = request(&app, path, method, &first).await;
        assert_eq!(response.status(), StatusCode::OK, "{path}");
        assert_eq!(response.headers()["x-isureal-read"], "owner");
    }
    assert_eq!(
        request(&auth_app, "/api/me", Method::GET, &first)
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        request(&auth_app, "/api/me", Method::GET, "initial-token")
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let second = login(&app).await;
    assert_ne!(first, second);
    assert_eq!(
        request(&app, "/api/me", Method::GET, &first).await.status(),
        StatusCode::UNAUTHORIZED
    );
    local_me(&app, &second).await;
    // A moved user still logs in at the original authority; routing by current
    // region would relay this login or accidentally write the edge's initial DB.
    let owner_log =
        crate::session_log::SessionLog::open(path.with_extension("owner.log"), Duration::ZERO)
            .unwrap();
    state
        .pin_session_authority(&owner_log, "alice", "europe")
        .await
        .unwrap();
    let mut moved = state.user("alice").unwrap();
    moved.region = "america".to_owned();
    state.record_registered_user(moved.clone()).await;
    assert_eq!(
        request(&auth_app, "/api/me", Method::GET, &second)
            .await
            .status(),
        StatusCode::OK
    );
    let after_move = login(&app).await;
    assert_eq!(
        request(&auth_app, "/api/me", Method::GET, &second)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        request(&auth_app, "/api/me", Method::GET, &after_move)
            .await
            .status(),
        StatusCode::OK
    );
    moved.region = "europe".to_owned();
    state.record_registered_user(moved).await;
    let second = after_move;
    // An owner restart changes the replication epoch, but not the dataset identity.
    replica
        .receive_batch(
            0,
            snapshot(&state, Some(&generation), "owner-restart"),
            &mut None,
        )
        .await
        .unwrap();
    ack_count(&acks, 2).await;
    local_me(&app, &second).await;
    assert_eq!(
        request(&app, "/api/auth/logout", Method::POST, &second)
            .await
            .status(),
        StatusCode::NO_CONTENT
    );
    assert_eq!(
        request(&app, "/api/me", Method::GET, &second)
            .await
            .status(),
        StatusCode::UNAUTHORIZED
    );
    let third = login(&app).await;
    let initialized = uuid::Uuid::new_v4().to_string();
    replica
        .receive_batch(
            0,
            snapshot(&state, Some(&initialized), "initialized"),
            &mut None,
        )
        .await
        .unwrap();
    ack_count(&acks, 3).await;
    assert_eq!(
        request(&app, "/api/me", Method::GET, &third).await.status(),
        StatusCode::UNAUTHORIZED
    );
    local_me(&app, "initial-token").await;
    let mut invalid = snapshot(&state, Some(&uuid::Uuid::new_v4().to_string()), "invalid");
    invalid.from = 10;
    assert!(replica.receive_batch(0, invalid, &mut None).await.is_err());
    local_me(&app, "initial-token").await;
    // A replaced stream cannot reset the authority using its old snapshot.
    replica.follow_generation.store(1, Ordering::Release);
    assert!(
        !replica
            .receive_batch(0, snapshot(&state, Some(&generation), "late"), &mut None)
            .await
            .unwrap()
    );
    local_me(&app, "initial-token").await;
    if let Some(marks) = marks {
        marks.abort();
        let _ = marks.await;
    }
    replica.mark_disconnected(&anyhow::anyhow!("test initialize reconnect"), &mut None).await;
    let response = request(&app, "/api/me", Method::GET, "initial-token").await;
    assert_eq!(response.headers()["x-isureal-read"], "owner");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let response = app.clone().oneshot(Request::builder()
        .method(Method::POST).uri("/api/auth/login")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(r#"{"username":"alice","secretKey":"correct-key"}"#))
        .unwrap()).await.unwrap();
    assert_eq!(response.headers()["x-isureal-read"], "owner");
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    let mut incompatible = snapshot(&state, Some(&initialized), "initialized");
    incompatible.synchronous_writes = false;
    incompatible.synchronous_user_auth = !fresh_reads;
    assert!(replica.receive_batch(1, incompatible, &mut None).await.is_err(),
        "seq cannot use auth-only ACKs; B requires the authorization contract");
    assert!(!crate::regional_session::local_ready());
    replica.receive_batch(1, snapshot(&state, Some(&initialized), "initialized"), &mut None)
        .await.unwrap();
    assert!(
        replica
            .receive_batch(1, snapshot(&state, None, "old-owner"), &mut None)
            .await
            .is_err()
    );
    assert!(!crate::regional_session::local_ready());
    assert_eq!(acks.load(Ordering::SeqCst), 3);
    server.abort();
    let _ = server.await;
}
