//! E734/E735：欧米の受け口の投稿の後、その利用者の履歴を複製が手元で返さないこと（B）と、
//! 持ち主が投稿の地域の待ちを処理の後に決め直すこと（A）
use super::tests::replica_with_session_mode;
use super::*;
use tower::ServiceExt;

fn bearer(token: &'static str) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(header::AUTHORIZATION, HeaderValue::from_static(token));
    headers
}

fn created(epoch: &str, seq: Option<u64>) -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert("x-isureal-state-epoch", epoch.parse().unwrap());
    if let Some(seq) = seq {
        headers.insert("x-isureal-state-seq", seq.into());
    }
    headers
}

/// test-token のほかに、同じ alice のログインし直した token を足す
async fn replica_with_relogin() -> Arc<Replica> {
    let replica = replica_with_session_mode("http://127.0.0.1:1".to_owned(), false).await;
    replica.receive_batch(0, Batch {
        cursor: Cursor { epoch: "writes".to_owned(), seq: 3 },
        from: 2,
        snapshot: None,
        changes: vec![(3, Change::Sessions {
            user_id: "alice".to_owned(),
            rows: ["test-token", "relogin-token"].map(|token| {
                (hex::encode(sha2::Sha256::digest(token.as_bytes())),
                    serde_json::from_value(serde_json::json!({
                        "user_id": "alice", "created_at": chrono::Utc::now(),
                    })).unwrap())
            }).into(),
        })],
        filtered: false,
        as_of_micros: None,
        synchronous_writes: false,
        synchronous_user_auth: false, blob_gc_nonce: None,
    }, &mut None).await.unwrap();
    replica
}

#[tokio::test]
async fn edge_post_holds_the_authors_history_until_applied_even_after_relogin() {
    let replica = replica_with_relogin().await;
    replica.remember_edge_write(&bearer("Bearer test-token"), &created("writes", Some(10)));
    let behind = Cursor { epoch: "writes".to_owned(), seq: 9 };
    let applied = Cursor { epoch: "writes".to_owned(), seq: 10 };
    assert!(!replica.caught_up_for(&bearer("Bearer test-token"), &behind));
    assert!(!replica.caught_up_for(&bearer("Bearer relogin-token"), &behind), "same user, new token");
    assert!(replica.caught_up_for(&bearer("Bearer relogin-token"), &applied));
    assert!(replica.caught_up_for(&bearer("Bearer test-token"), &applied));
}

#[tokio::test]
async fn edge_response_without_a_cursor_does_not_pin_the_user_to_the_owner() {
    let replica = replica_with_relogin().await;
    replica.remember_edge_write(&bearer("Bearer test-token"), &created("writes", None));
    let applied = Cursor { epoch: "writes".to_owned(), seq: 3 };
    assert!(replica.caught_up_for(&bearer("Bearer relogin-token"), &applied));
}

#[test]
fn post_writes_are_the_late_wait_targets() {
    assert!(is_post_write(&Method::POST, "/api/posts"));
    assert!(is_post_write(&Method::DELETE, "/api/posts/p1"));
    assert!(is_post_write(&Method::PATCH, "/api/posts/p1"));
    assert!(!is_post_write(&Method::POST, "/api/posts/p1/comments"));
    assert!(!is_post_write(&Method::POST, "/api/friend-requests"));
}

#[tokio::test(start_paused = true)]
#[ignore = "isolated process: installs the owner with ACK=auth"]
async fn post_with_a_token_unknown_before_the_handler_still_waits_for_replicas() {
    let mut journal = Journal::new(
        ["europe", "america"].map(str::to_owned),
        HeaderValue::from_static("test-only-edge-ryw-integration-0000"),
    );
    journal.ack_sync = true;
    journal.ack_auth_only = true;
    journal.ack_skip_sessions = false;
    let journal = Arc::new(journal);
    let state = crate::state::replication::install_test_owner(journal.clone()).await;
    state.record_registered_user(crate::user::User {
        id: "eu-user".to_owned(), username: "eu-user".to_owned(),
        region: "europe".to_owned(), status: "active".to_owned(),
        ..Default::default()
    }).await;
    let publish = journal.clone();
    // 処理の中で token を取り込む（session.rs の import_login と同じ順）。"never" は取り込まない
    let app = axum::Router::new().fallback(move |req: Request| {
        let journal = publish.clone();
        async move {
            let token = req.headers()[header::AUTHORIZATION].to_str().unwrap()
                .strip_prefix("Bearer ").unwrap().to_owned();
            if token != "never" {
                state.mirror_session_record(crate::session_log::Record::Login {
                    user_id: "eu-user".to_owned(),
                    token_hash: hex::encode(sha2::Sha256::digest(token.as_bytes())),
                    created_at: chrono::Utc::now(),
                });
            }
            journal.publish(Change::User { id: "eu-user".to_owned(), user: None });
            StatusCode::CREATED
        }
    }).layer(axum::middleware::from_fn_with_state(None::<Arc<Replica>>, dispatch));
    let post = |token: &str| app.clone().oneshot(Request::builder().method(Method::POST)
        .uri("/api/posts").header(header::AUTHORIZATION, format!("Bearer {token}"))
        .body(Body::empty()).unwrap());

    // 未着の token：処理の後に地域（europe）が決まり、europe の ACK まで返さない
    let response = post("imported-in-handler");
    tokio::pin!(response);
    assert!(tokio::time::timeout(Duration::from_millis(10), &mut response).await.is_err());
    journal.acknowledge("europe", &journal.cursor());
    assert_eq!(tokio::time::timeout(Duration::from_millis(10), &mut response)
        .await.unwrap().unwrap().status(), StatusCode::CREATED);

    // 処理の後も決まらない token：全複製を待つ（europe だけでは返さない）
    let response = post("never");
    tokio::pin!(response);
    assert!(tokio::time::timeout(Duration::from_millis(10), &mut response).await.is_err());
    let cursor = journal.cursor();
    journal.acknowledge("europe", &cursor);
    assert!(tokio::time::timeout(Duration::from_millis(10), &mut response).await.is_err());
    journal.acknowledge("america", &cursor);
    assert_eq!(tokio::time::timeout(Duration::from_millis(10), &mut response)
        .await.unwrap().unwrap().status(), StatusCode::CREATED);

    // 届かなければ上限の後に 201 のまま（投稿は再送で二重にしない）
    let response = post("never");
    tokio::pin!(response);
    assert!(tokio::time::timeout(Duration::from_millis(1900), &mut response).await.is_err());
    assert_eq!(tokio::time::timeout(Duration::from_millis(200), &mut response)
        .await.unwrap().unwrap().status(), StatusCode::CREATED);
}
