//! M1: run the ignored test in its own process with LOCAL=history and WAIT_MS=5.
use super::*;
use std::sync::atomic::Ordering;
use tower::ServiceExt;

fn batch(epoch: &str, seq: u64, snapshot: Option<Snapshot>, changes: Vec<Change>) -> Batch {
    let from = seq - changes.len() as u64;
    Batch {
        cursor: Cursor {
            epoch: epoch.to_owned(),
            seq,
        },
        from,
        snapshot,
        changes: changes
            .into_iter()
            .enumerate()
            .map(|(i, change)| (from + i as u64 + 1, change))
            .collect(),
        filtered: true,
        as_of_micros: None,
        synchronous_writes: false,
        synchronous_user_auth: false, blob_gc_nonce: None,
    }
}

#[tokio::test]
#[ignore = "isolated process: ISUREAL_REPLICA_LOCAL=history ISUREAL_HISTORY_SESSION_WAIT_MS=5"]
async fn m1_history_login_gap_logout_and_resnapshot() {
    assert!(*HISTORY_ONLY && !local_sessions());
    assert_eq!(*HISTORY_SESSION_WAIT, Duration::from_millis(5));
    let mut journal = Journal::new(
        [
            "europe".to_owned(),
            "america".to_owned(),
            "asia2".to_owned(),
        ],
        HeaderValue::from_static("test-only-m1-journal-token-0000"),
    );
    journal.regions = parse_replicas("europe,america,asia2:asia")
        .unwrap()
        .into_iter()
        .collect();
    let journal = Arc::new(journal);
    let local_state = crate::state::replication::install_test_owner(journal.clone()).await;
    let valid = Arc::new(std::sync::atomic::AtomicBool::new(true));
    let owner_valid = valid.clone();
    let owner = axum::Router::new()
        .route(
            "/api/memories",
            axum::routing::get(move |headers: HeaderMap| {
                let valid = owner_valid.clone();
                async move {
                    assert_eq!(headers[header::HOST], "asia.isureal.internal");
                    assert_eq!(headers["x-client-ip"], "198.51.100.7");
                    if valid.load(Ordering::SeqCst)
                        && headers[header::AUTHORIZATION] == "Bearer test-token"
                    {
                        ([("x-test-source", "owner")], "history-body").into_response()
                    } else {
                        StatusCode::UNAUTHORIZED.into_response()
                    }
                }
            }),
        )
        .route(
            "/_internal/state/ack",
            axum::routing::get(|| async { StatusCode::OK }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut replica = tests::test_replica(format!("http://{}", listener.local_addr().unwrap()));
    let server = tokio::spawn(async move {
        axum::serve(listener, owner).await.unwrap();
    });
    let r = Arc::get_mut(&mut replica).unwrap();
    r.name = "asia2".to_owned();
    r.region = "asia".to_owned();
    r.forward_host = HeaderValue::from_static("asia.isureal.internal");
    r.state = local_state.clone();
    let user = Change::User {
        id: "alice".to_owned(),
        user: Some(crate::user::User {
            id: "alice".to_owned(),
            username: "alice".to_owned(),
            region: "asia".to_owned(),
            status: "active".to_owned(),
            ..Default::default()
        }),
    };
    replica
        .receive_batch(
            0,
            batch(
                "m1",
                0,
                Some(crate::state::replication::empty_snapshot_for_test()),
                vec![],
            ),
            &mut None,
        )
        .await
        .unwrap();
    replica
        .receive_batch(0, batch("m1", 1, None, vec![user]), &mut None)
        .await
        .unwrap();
    let context = Arc::new(crate::context::HandlerContext {
        db: sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://test-only@127.0.0.1:1/unused")
            .unwrap(),
        config: crate::config::Config {
            region: "asia".to_owned(),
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
    let app = axum::Router::new()
        .route(
            "/api/memories",
            axum::routing::get(|req: Request| async move {
                assert_eq!(crate::session::get_session(&req).unwrap().user_id, "alice");
                ([("x-test-source", "replica")], "history-body")
            })
            .route_layer(axum::middleware::from_fn_with_state(
                (context, true),
                crate::session::session_middleware,
            )),
        )
        .layer(axum::middleware::from_fn_with_state(
            Some(replica.clone()),
            dispatch,
        ));
    let request = || {
        Request::builder()
            .uri("/api/memories?month=2026-01")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .header("x-client-ip", "198.51.100.7")
            .body(Body::empty())
            .unwrap()
    };
    // Successful login's session has not arrived yet: owner fallback, not 401.
    let response = app.clone().oneshot(request()).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-test-source"], "owner");
    let expected = to_bytes(response.into_body(), 1024).await.unwrap();
    let sessions = Change::Sessions {
        user_id: "alice".to_owned(),
        rows: vec![(
            hex::encode(sha2::Sha256::digest(b"test-token")),
            serde_json::from_value(
                serde_json::json!({"user_id": "alice", "created_at": chrono::Utc::now()}),
            )
            .unwrap(),
        )],
    };
    replica
        .receive_batch(0, batch("m1", 2, None, vec![sessions]), &mut None)
        .await
        .unwrap();
    let response = app.clone().oneshot(request()).await.unwrap();
    assert_eq!(response.headers()["x-test-source"], "replica");
    assert_eq!(
        to_bytes(response.into_body(), 1024).await.unwrap(),
        expected
    );
    assert_eq!(session_region(request().headers()).as_deref(), Some("asia"));
    let wait = auth_wait(&Method::POST, "/api/auth/logout", request().headers(), false).unwrap();
    assert!(wait.strict && matches!(wait.scope, WaitScope::Region(ref region) if region == "asia"));
    // The Asia logout cannot finish until asia2 applies the revocation.
    journal.publish(Change::Sessions {
        user_id: "alice".to_owned(),
        rows: vec![],
    });
    let cursor = journal.cursor();
    journal.acknowledge("europe", &cursor);
    journal.acknowledge("america", &cursor);
    let pending = journal.wait_region_applied("asia", Duration::from_secs(1));
    tokio::pin!(pending);
    assert!(
        tokio::time::timeout(Duration::from_millis(10), &mut pending)
            .await
            .is_err()
    );
    valid.store(false, Ordering::SeqCst);
    replica
        .receive_batch(
            0,
            batch(
                "m1",
                3,
                None,
                vec![Change::Sessions {
                    user_id: "alice".to_owned(),
                    rows: vec![],
                }],
            ),
            &mut None,
        )
        .await
        .unwrap();
    journal.acknowledge("asia2", &cursor);
    assert!(pending.await);
    assert_eq!(
        app.clone().oneshot(request()).await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    // Restart receives a fresh snapshot; initialize replaces its epoch and drops sessions.
    replica.receive_batch(0, batch("m1", 4, None, vec![Change::Sessions {
        user_id: "alice".to_owned(), rows: vec![(hex::encode(sha2::Sha256::digest(b"test-token")),
            serde_json::from_value(serde_json::json!({"user_id": "alice", "created_at": chrono::Utc::now()})).unwrap())],
    }]), &mut None).await.unwrap();
    let snapshot = crate::state::replication::session_snapshot_for_test(&replica.state, None);
    let mut restarted = tests::test_replica("http://127.0.0.1:1".to_owned());
    let r = Arc::get_mut(&mut restarted).unwrap();
    r.name = "asia2".to_owned();
    r.region = "asia".to_owned();
    restarted
        .receive_batch(0, batch("m1", 4, Some(snapshot), vec![]), &mut None)
        .await
        .unwrap();
    assert!(restarted.history_allowed(request().headers()));
    restarted
        .receive_batch(
            0,
            batch(
                "initialized",
                0,
                Some(crate::state::replication::empty_snapshot_for_test()),
                vec![],
            ),
            &mut None,
        )
        .await
        .unwrap();
    assert!(!restarted.history_allowed(request().headers()));
    server.abort();
}

#[tokio::test]
#[ignore = "requires HAPROXY_BIN; native routing test without a database"]
async fn m1_haproxy_routes_memories_only() {
    struct Process(std::process::Child);
    impl Drop for Process {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    async fn backend(label: &'static str) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let app = axum::Router::new().fallback(move |req: Request| async move {
            format!(
                "{label}|{}|{}|{}|{}|{}",
                req.method(),
                req.uri(),
                req.headers()[header::HOST].to_str().unwrap(),
                req.headers()[header::AUTHORIZATION].to_str().unwrap(),
                req.headers()["x-client-ip"].to_str().unwrap()
            )
        });
        (
            addr,
            tokio::spawn(async move {
                axum::serve(listener, app).await.unwrap();
            }),
        )
    }
    let bin = std::env::var("HAPROXY_BIN").unwrap();
    let (owner, owner_task) = backend("owner").await;
    let (replica, replica_task) = backend("replica").await;
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let frontend = port.local_addr().unwrap();
    let path = std::env::temp_dir().join(format!("isureal-m1-{}.cfg", uuid::Uuid::new_v4()));
    let config = include_str!("../../../../hosts/isucon1/etc/haproxy/haproxy.cfg")
        .replace("bind 0.0.0.0:80", &format!("bind {frontend}"))
        .replace("127.0.0.1:8080", &owner)
        .replace("192.168.4.10:8080", &replica)
        .replace("inter 1s", "inter 20ms");
    // macOS cannot splice; the exact Linux config is checked before deployment.
    #[cfg(not(target_os = "linux"))]
    let config = config.replace("    option splice-auto\n", "");
    std::fs::write(&path, config).unwrap();
    assert!(
        std::process::Command::new(&bin)
            .args(["-c", "-f"])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    drop(port);
    let mut process = Process(
        std::process::Command::new(bin)
            .args(["-db", "-f"])
            .arg(&path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while tokio::net::TcpStream::connect(frontend).await.is_err() {
            assert!(process.0.try_wait().unwrap().is_none());
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    let client: Client<HttpConnector, Body> = Client::builder(TokioExecutor::new()).build_http();
    async fn fetch(
        client: &Client<HttpConnector, Body>,
        frontend: std::net::SocketAddr,
        method: Method,
        path: &str,
    ) -> String {
        let req = Request::builder()
            .method(method)
            .uri(format!("http://{frontend}{path}"))
            .header(header::HOST, "asia.isureal.internal")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .header("x-client-ip", "198.51.100.7")
            .body(Body::empty())
            .unwrap();
        let response = client.request(req).await.unwrap();
        let body = to_bytes(Body::new(response.into_body()), 4096)
            .await
            .unwrap();
        String::from_utf8(body.to_vec()).unwrap()
    }
    for (method, path, source) in [
        (Method::GET, "/api/memories?month=2026-01", "replica"),
        (Method::GET, "/api/memories/2026-01-01", "replica"),
        (Method::POST, "/api/memories", "owner"),
        (Method::GET, "/api/memoriesx", "owner"),
        (Method::GET, "/api/me/export", "owner"),
        (Method::GET, "/api/images/test", "owner"),
        (Method::POST, "/api/auth/login", "owner"),
        (Method::POST, "/api/auth/logout", "owner"),
        (Method::POST, "/initialize", "owner"),
    ] {
        let body = fetch(&client, frontend, method.clone(), path).await;
        assert_eq!(
            body,
            format!(
                "{source}|{method}|{path}|asia.isureal.internal|Bearer test-token|198.51.100.7"
            )
        );
    }
    replica_task.abort();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let body = fetch(
        &client,
        frontend,
        Method::GET,
        "/api/memories?month=2026-01",
    )
    .await;
    assert!(body.starts_with("owner|"), "{body}");
    drop(process);
    owner_task.abort();
    std::fs::remove_file(path).unwrap();
}
