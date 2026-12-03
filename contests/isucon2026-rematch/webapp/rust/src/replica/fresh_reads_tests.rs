use super::*;
use tower::ServiceExt;

fn request() -> Request {
    Request::builder()
        .uri("/api/feeds/friends")
        .header(header::AUTHORIZATION, "Bearer test-token")
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
#[ignore = "isolated process: LOCAL=all FRESH_WAIT_MS=150, no regional authority log"]
async fn fresh_reads_wait_for_block_delete_and_never_use_stale_or_partial_state() {
    assert!(*FULL_READS && !*SEQ_READS && FRESH_WAIT.is_some());
    assert!(!crate::regional_session::local_configured());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, axum::Router::new().fallback(|| async { "owner" }))
            .await
            .unwrap();
    });
    let replica = tests::replica_with_session_mode(origin, false).await;
    let state = replica.state.clone();
    let app = axum::Router::new()
        .route(
            "/api/feeds/friends",
            axum::routing::get(move || {
                let state = state.clone();
                async move {
                    if state.relation("alice", "bob").0 && state.is_gone_post("deleted-post") {
                        (StatusCode::FORBIDDEN, "blocked+deleted")
                    } else {
                        (StatusCode::OK, "stale")
                    }
                }
            }),
        )
        .layer(axum::middleware::from_fn_with_state(
            Some(replica.clone()),
            dispatch,
        ));
    let response = tokio::spawn(app.clone().oneshot(request()));
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(
        !response.is_finished(),
        "no post-arrival mark has been applied"
    );
    let before = replica.progress.read().await.cursor.clone();
    let changes = vec![
        (
            before.seq + 1,
            Change::Relationship {
                a: "alice".to_owned(),
                b: "bob".to_owned(),
                friend: false,
                blocked: true,
                a_follows: false,
                b_follows: false,
            },
        ),
        (
            before.seq + 2,
            Change::Post {
                id: "deleted-post".to_owned(),
                post: None,
                gone: true,
            },
        ),
    ];
    replica
        .receive_batch(
            0,
            Batch {
                cursor: Cursor {
                    epoch: before.epoch,
                    seq: before.seq + 2,
                },
                from: before.seq,
                snapshot: None,
                changes,
                filtered: false,
                as_of_micros: Some(chrono::Utc::now().timestamp_micros()),
                synchronous_writes: false,
                synchronous_user_auth: false, blob_gc_nonce: None,
            },
            &mut None,
        )
        .await
        .unwrap();
    let response = response.await.unwrap().unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert_eq!(response.headers()["x-isureal-read"], "replica");
    assert_eq!(
        to_bytes(response.into_body(), 100).await.unwrap(),
        "blocked+deleted"
    );

    // No later mark arrives. The next request must use the owner, not the state
    // that was valid for the previous request.
    let response = app.clone().oneshot(request()).await.unwrap();
    assert_eq!(response.headers()["x-isureal-read"], "owner");
    assert_eq!(to_bytes(response.into_body(), 100).await.unwrap(), "owner");

    // An invalid stream frame must not publish its future timestamp.
    let cursor = replica.progress.read().await.cursor.clone();
    let invalid = Batch {
        from: cursor.seq + 1,
        cursor: cursor.clone(),
        snapshot: None,
        changes: Vec::new(),
        filtered: false,
        as_of_micros: Some(i64::MAX),
        synchronous_writes: false,
        synchronous_user_auth: false, blob_gc_nonce: None,
    };
    assert!(replica.receive_batch(0, invalid, &mut None).await.is_err());
    assert_ne!(replica.progress.read().await.as_of_micros, Some(i64::MAX));
    replica
        .mark_disconnected(&anyhow::anyhow!("test stream ended"), &mut None)
        .await;
    assert!(replica.progress.read().await.as_of_micros.is_none());
    let response = app.clone().oneshot(request()).await.unwrap();
    assert_eq!(response.headers()["x-isureal-read"], "owner");

    // A current mark on a filtered stream cannot make incomplete full reads safe.
    replica
        .receive_batch(
            0,
            Batch {
                from: cursor.seq,
                cursor,
                snapshot: None,
                changes: Vec::new(),
                filtered: true,
                as_of_micros: Some(i64::MAX),
                synchronous_writes: false,
                synchronous_user_auth: false, blob_gc_nonce: None,
            },
            &mut None,
        )
        .await
        .unwrap();
    let response = app.oneshot(request()).await.unwrap();
    assert_eq!(response.headers()["x-isureal-read"], "owner");

    // Restore a complete snapshot. A handler requiring SQL still retries on
    // the owner, even when the freshness check succeeds.
    let snapshot = crate::state::replication::session_snapshot_for_test(&replica.state, None);
    replica
        .receive_batch(
            0,
            Batch {
                from: 0,
                cursor: Cursor {
                    epoch: "reconnected".to_owned(),
                    seq: 0,
                },
                snapshot: Some(snapshot),
                changes: Vec::new(),
                filtered: false,
                as_of_micros: Some(i64::MAX),
                synchronous_writes: false,
                synchronous_user_auth: false, blob_gc_nonce: None,
            },
            &mut None,
        )
        .await
        .unwrap();
    let retry = axum::Router::new()
        .route(
            "/api/feeds/friends",
            axum::routing::get(|| async { Error::ReadFromOwner }),
        )
        .layer(axum::middleware::from_fn_with_state(
            Some(replica),
            dispatch,
        ));
    let response = retry.oneshot(request()).await.unwrap();
    assert_eq!(response.headers()["x-isureal-read"], "owner");
    assert_eq!(to_bytes(response.into_body(), 100).await.unwrap(), "owner");
    server.abort();
    let _ = server.await;
}

fn get(path: &str) -> Request {
    Request::builder()
        .uri(path)
        .header(header::AUTHORIZATION, "Bearer test-token")
        .body(Body::empty())
        .unwrap()
}

/// 持ち主が書き込みを確定した後に流す印（その時刻までの差分を欠けなく含む）
async fn apply_mark(replica: &Arc<Replica>, changes: Vec<Change>) {
    let before = replica.progress.read().await.cursor.clone();
    let changes: Vec<_> = changes
        .into_iter()
        .enumerate()
        .map(|(index, change)| (before.seq + 1 + index as u64, change))
        .collect();
    let seq = before.seq + changes.len() as u64;
    replica
        .receive_batch(
            0,
            Batch {
                cursor: Cursor {
                    epoch: before.epoch,
                    seq,
                },
                from: before.seq,
                snapshot: None,
                changes,
                filtered: false,
                as_of_micros: Some(chrono::Utc::now().timestamp_micros()),
                synchronous_writes: false,
                synchronous_user_auth: false,
                blob_gc_nonce: None,
            },
            &mut None,
        )
        .await
        .unwrap();
}

fn relationship(friend: bool, blocked: bool) -> Change {
    Change::Relationship {
        a: "alice".to_owned(),
        b: "bob".to_owned(),
        friend,
        blocked,
        a_follows: false,
        b_follows: false,
    }
}

fn bob(status: &str) -> Change {
    Change::User {
        id: "bob".to_owned(),
        user: Some(crate::user::User {
            id: "bob".to_owned(),
            username: "bob".to_owned(),
            region: "asia".to_owned(),
            status: status.to_owned(),
            ..crate::user::User::default()
        }),
    }
}

// main 依頼（B の採用の前の境界）：持ち主で友達の解除・ブロック・退会を確定した後に欧米の直受けへ届いた
// feeds・users・posts/:id の読みは、到着より後の印（＝その書き込みを含む）を当ててから手元で返す。印が上限
// （FRESH_WAIT 150ms）までに来なければ持ち主へ中継し、手元の古い状態では返さない。
#[tokio::test]
#[ignore = "isolated process: LOCAL=all FRESH_WAIT_MS=150, no regional authority log"]
async fn reads_after_unfriend_block_and_deletion_use_the_new_authorization_or_the_owner() {
    assert!(*FULL_READS && !*SEQ_READS && FRESH_WAIT.is_some());
    assert!(!crate::regional_session::local_configured());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, axum::Router::new().fallback(|| async { "owner" }))
            .await
            .unwrap();
    });
    let replica = tests::replica_with_session_mode(origin, false).await;
    // 読みの手前の状態：bob は有効で alice の友達
    apply_mark(&replica, vec![bob("active"), relationship(true, false)]).await;
    let state = replica.state.clone();
    // 手元の handler は、返す時点の認可（友達・ブロック・bob が有効な利用者として引けるか）をそのまま本文にする。
    // `user()` は有効な利用者だけを返すので、退会を当てた後は引けない（gone）
    let view = move || {
        let state = state.clone();
        async move {
            let (blocked, friend) = state.relation("alice", "bob");
            let bob = if state.user("bob").is_some() {
                "active"
            } else {
                "gone"
            };
            format!("friend={friend} blocked={blocked} bob={bob}")
        }
    };
    let app = axum::Router::new()
        .route("/api/feeds/friends", axum::routing::get(view.clone()))
        .route("/api/users", axum::routing::get(view.clone()))
        .route("/api/posts/{id}", axum::routing::get(view))
        .layer(axum::middleware::from_fn_with_state(
            Some(replica.clone()),
            dispatch,
        ));
    let read = |path: &'static str| tokio::spawn(app.clone().oneshot(get(path)));
    let body = |response: Response| async move {
        let read = response.headers()["x-isureal-read"]
            .to_str()
            .unwrap()
            .to_owned();
        let body = to_bytes(response.into_body(), 200).await.unwrap();
        (read, String::from_utf8(body.to_vec()).unwrap())
    };

    // 1. 友達の解除の確定の後に届いた feeds：解除を含む印を当ててから、友達でない認可で返す
    let pending = read("/api/feeds/friends");
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(!pending.is_finished(), "waits for a mark after its arrival");
    apply_mark(&replica, vec![relationship(false, false)]).await;
    let (from, text) = body(pending.await.unwrap().unwrap()).await;
    assert_eq!(
        (from.as_str(), text.as_str()),
        ("replica", "friend=false blocked=false bob=active")
    );

    // 2. ブロックの確定の後に届いた users
    let pending = read("/api/users");
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(!pending.is_finished());
    apply_mark(&replica, vec![relationship(false, true)]).await;
    let (from, text) = body(pending.await.unwrap().unwrap()).await;
    assert_eq!(
        (from.as_str(), text.as_str()),
        ("replica", "friend=false blocked=true bob=active")
    );

    // 3. 退会の確定の後に届いた posts/:id
    let pending = read("/api/posts/p1");
    tokio::time::sleep(Duration::from_millis(10)).await;
    assert!(!pending.is_finished());
    apply_mark(&replica, vec![bob("deleted")]).await;
    let (from, text) = body(pending.await.unwrap().unwrap()).await;
    assert_eq!(
        (from.as_str(), text.as_str()),
        ("replica", "friend=false blocked=true bob=gone")
    );

    // 4. 複製が遅れて到着より後の印が来ない：3 つとも上限の後に持ち主へ中継し、手元の状態では返さない
    for path in ["/api/feeds/friends", "/api/users", "/api/posts/p1"] {
        let started = std::time::Instant::now();
        let (from, text) = body(read(path).await.unwrap().unwrap()).await;
        assert_eq!((from.as_str(), text.as_str()), ("owner", "owner"), "{path}");
        assert!(
            started.elapsed() >= Duration::from_millis(140),
            "{path} waited for a mark first"
        );
    }
    server.abort();
    let _ = server.await;
}

fn newbie(display_name: &str, image: Option<&str>) -> Change {
    Change::User {
        id: "newbie".to_owned(),
        user: Some(crate::user::User {
            id: "newbie".to_owned(),
            username: "newbie".to_owned(),
            display_name: display_name.to_owned(),
            profile_image_id: image.map(str::to_owned),
            region: "asia".to_owned(),
            status: "active".to_owned(),
            ..crate::user::User::default()
        }),
    }
}

// 依頼 S（ISUREAL_FRESH_USER_WAIT=region を B で有効にする前の境界）：走行中に登録した利用者が表示名・最初の画像を
// 変えた直後（持ち主は本人の地域の複製だけ待って応答する）に、別の地域の受け口へ届いた users/:id・feeds・posts/:id の読みは、
// 到着より後の印（＝その書き込みを含む）を当ててから新しい値で返す。印が来なければ持ち主へ中継し、古い値では返さない。
#[tokio::test]
#[ignore = "isolated process: LOCAL=all FRESH_WAIT_MS=150, no regional authority log"]
async fn other_region_reads_after_a_new_users_profile_change_see_it_or_use_the_owner() {
    assert!(*FULL_READS && !*SEQ_READS && FRESH_WAIT.is_some());
    assert!(!crate::regional_session::local_configured());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, axum::Router::new().fallback(|| async { "owner" }))
            .await
            .unwrap();
    });
    let replica = tests::replica_with_session_mode(origin, false).await;
    apply_mark(&replica, vec![newbie("registered", None)]).await;
    let state = replica.state.clone();
    let view = move || {
        let state = state.clone();
        async move {
            let user = state.user("newbie").unwrap();
            format!("name={} image={:?}", user.display_name, user.profile_image_id)
        }
    };
    let app = axum::Router::new()
        .route("/api/feeds/friends", axum::routing::get(view.clone()))
        .route("/api/users/{id}", axum::routing::get(view.clone()))
        .route("/api/posts/{id}", axum::routing::get(view))
        .layer(axum::middleware::from_fn_with_state(Some(replica.clone()), dispatch));
    let read = |path: &'static str| tokio::spawn(app.clone().oneshot(get(path)));
    let body = |response: Response| async move {
        let read = response.headers()["x-isureal-read"].to_str().unwrap().to_owned();
        let body = to_bytes(response.into_body(), 200).await.unwrap();
        (read, String::from_utf8(body.to_vec()).unwrap())
    };

    // 1〜3. 表示名の変更（PATCH /api/me）、最初の画像、さらに表示名の変更の確定の後に届いた読み
    let steps = [
        ("/api/users/newbie", newbie("renamed", None), "name=renamed image=None"),
        ("/api/feeds/friends", newbie("renamed", Some("img-1")), "name=renamed image=Some(\"img-1\")"),
        ("/api/posts/p1", newbie("again", Some("img-1")), "name=again image=Some(\"img-1\")"),
    ];
    for (path, change, expected) in steps {
        let pending = read(path);
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert!(!pending.is_finished(), "{path} waits for a mark after its arrival");
        apply_mark(&replica, vec![change]).await;
        let (from, text) = body(pending.await.unwrap().unwrap()).await;
        assert_eq!((from.as_str(), text.as_str()), ("replica", expected), "{path}");
    }

    // 4. 印が来ない：上限の後に持ち主へ中継し、手元の状態では返さない
    for path in ["/api/feeds/friends", "/api/users/newbie", "/api/posts/p1"] {
        let (from, text) = body(read(path).await.unwrap().unwrap()).await;
        assert_eq!((from.as_str(), text.as_str()), ("owner", "owner"), "{path}");
    }
    server.abort();
    let _ = server.await;
}
