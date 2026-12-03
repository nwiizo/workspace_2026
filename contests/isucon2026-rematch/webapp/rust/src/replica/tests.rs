use super::*;
use super::dispatch::*;
use super::session_lookup::*;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;

fn journal() -> Journal {
    Journal::new(
        ["europe".to_owned(), "america".to_owned()],
        HeaderValue::from_static("test-only-not-a-deployment-token-0000"),
    )
}

fn change() -> Change {
    Change::Date(chrono::NaiveDate::from_ymd_opt(2026, 11, 8).unwrap())
}

#[test]
fn repeated_acks_only_wake_waiters_when_progress_changes() {
    let journal = journal();
    let mut changed = journal.changed.subscribe();
    let zero = journal.cursor();
    // None -> Some(0) is real progress for the initial snapshot.
    assert!(journal.acknowledge("europe", &zero));
    assert!(changed.has_changed().unwrap());
    changed.borrow_and_update();
    assert!(journal.acknowledge("europe", &zero));
    assert!(
        !changed.has_changed().unwrap(),
        "an unchanged ACK must not wake the other edge's idle poll"
    );
    assert!(journal.acknowledge("america", &zero));
    assert!(changed.has_changed().unwrap());
    changed.borrow_and_update();

    journal.publish(change());
    changed.borrow_and_update();
    let next = journal.cursor();
    assert!(journal.acknowledge("europe", &next));
    assert!(changed.has_changed().unwrap());
    changed.borrow_and_update();
    assert!(journal.acknowledge("europe", &next));
    assert!(journal.acknowledge("europe", &zero));
    assert!(!changed.has_changed().unwrap());
    assert_eq!(journal.log.lock().unwrap().acks["europe"], Some(next.seq));
}

#[tokio::test(start_paused = true)]
async fn successful_write_requires_every_replica_to_apply() {
    let journal = journal();
    journal.publish(change());
    let target = journal.cursor();
    assert!(journal.acknowledge("europe", &target));
    let wait = journal.wait_applied(&target);
    tokio::pin!(wait);
    // Europe's ACK alone must not unblock even at an idle point.
    assert!(
        tokio::time::timeout(Duration::from_millis(100), &mut wait)
            .await
            .is_err()
    );
    assert!(journal.acknowledge("america", &target));
    wait.await.unwrap();
}

#[tokio::test(start_paused = true)]
async fn missing_replica_never_counts_as_an_ack_at_sequence_zero() {
    let journal = journal();
    assert!(journal.wait_applied(&journal.cursor()).await.is_err());
}

#[tokio::test]
async fn reset_allows_old_cursors_to_resnapshot_without_counting_their_acks() {
    let journal = journal();
    journal.publish(change());
    let old = journal.cursor();
    journal.reset();
    assert!(journal.wait_applied(&old).await.is_err());
    assert!(old.seq > journal.cursor().seq);
    assert!(journal.acknowledge("europe", &old));
    assert!(!journal.acknowledge("unknown", &old));
    assert!(
        journal
            .log
            .lock()
            .unwrap()
            .acks
            .values()
            .all(Option::is_none)
    );
    let mut future = journal.cursor();
    future.seq += 1;
    assert!(!journal.acknowledge("europe", &future));
}

#[test]
fn gap_and_epoch_mismatch_are_rejected_before_apply() {
    let current = Cursor {
        epoch: "epoch-a".to_owned(),
        seq: 10,
    };
    let mut batch = Batch {
        cursor: Cursor {
            epoch: current.epoch.clone(),
            seq: 12,
        },
        from: 10,
        snapshot: None,
        changes: vec![(12, change())],
        filtered: false,
        as_of_micros: None,
        synchronous_writes: false,
        synchronous_user_auth: false, blob_gc_nonce: None,
    };
    assert!(batch.validate(&current).is_err());
    batch.changes = vec![(11, change()), (12, change())];
    batch.validate(&current).unwrap();
    batch.cursor.epoch = "epoch-b".to_owned();
    assert!(batch.validate(&current).is_err());
}

#[test]
fn unknown_or_future_acks_do_not_make_a_write_ready() {
    let journal = journal();
    let mut cursor = journal.cursor();
    assert!(!journal.acknowledge("unknown", &cursor));
    cursor.seq += 1;
    assert!(!journal.acknowledge("europe", &cursor));
    assert!(journal.log.lock().unwrap().acks["europe"].is_none());
}

#[tokio::test]
async fn disabled_owner_cannot_acknowledge_success() {
    let journal = journal();
    let cursor = journal.cursor();
    journal.acknowledge("europe", &cursor);
    journal.acknowledge("america", &cursor);
    journal.disable();
    assert!(journal.wait_applied(&cursor).await.is_err());
}

#[test]
fn hop_headers_and_connection_named_headers_are_removed() {
    let mut headers = HeaderMap::new();
    headers.insert(
        "connection",
        HeaderValue::from_static("keep-alive, x-private-hop"),
    );
    headers.insert("x-private-hop", HeaderValue::from_static("private"));
    headers.insert(
        "authorization",
        HeaderValue::from_static("Bearer user-token"),
    );
    strip_hop_headers(&mut headers);
    assert!(!headers.contains_key("connection"));
    assert!(!headers.contains_key("x-private-hop"));
    assert!(headers.contains_key("authorization"));
}

#[test]
fn writes_notifications_and_uncovered_reads_are_proxied() {
    assert!(!local_read(&Method::POST, "/api/posts"));
    assert!(!local_read(&Method::GET, "/api/notifications"));
    assert!(!local_read(&Method::GET, "/api/memories"));
    assert!(!local_read(&Method::GET, "/api/relationships/friends"));
    assert!(local_read(&Method::GET, "/api/feeds/friends"));
}

// 延長戦 15：先読みの poll（noack）は既知の複製・未来でない位置だけを受け、ACK には数えない
#[test]
fn prefetch_polls_are_validated_without_counting_as_acks() {
    let journal = journal();
    journal.publish(change());
    let current = journal.cursor();
    assert!(journal.knows("europe", &current));
    assert!(!journal.knows("asia", &current));
    let future = Cursor {
        epoch: current.epoch.clone(),
        seq: current.seq + 1,
    };
    assert!(!journal.knows("europe", &future));
    assert_eq!(journal.log.lock().unwrap().acks["europe"], None);
    assert!(journal.acknowledge("europe", &current));
    assert_eq!(journal.log.lock().unwrap().acks["europe"], Some(current.seq));
}

// 延長戦 15（アドバイザー H3）：利用者の値を変える書き込みは全複製を待ち、届かなければ 503（strict）。
// 地域を引く書き込み（logout・投稿）は持ち主の状態が要るので、状態の無い試験では待たない
#[test]
fn auth_wait_classifies_user_changes_as_all_replica_strict_waits() {
    let headers = HeaderMap::new();
    for (method, path) in [
        (Method::PATCH, "/api/me"),
        (Method::PUT, "/api/me/profile-image"),
        (Method::DELETE, "/api/me/profile-image"),
    ] {
        let wait = auth_wait(&method, path, &headers, false).expect(path);
        assert!(matches!(wait.scope, WaitScope::All) && wait.strict, "{path}");
    }
    assert!(auth_wait(&Method::GET, "/api/me", &headers, false).is_none());
    assert!(auth_wait(&Method::POST, "/api/friend-requests", &headers, false).is_none());
    assert!(auth_wait(&Method::POST, "/api/auth/logout", &headers, false).is_none());
    // E431：退会・管理者の操作は地域の複製だけ（状態の無い試験では地域を引けないので待たない）
    assert!(auth_wait(&Method::POST, "/api/me/account-deletion", &headers, false).is_none());
    assert!(auth_wait(&Method::PUT, "/api/admin/users/u1/certification", &headers, false).is_none());
}

#[test]
#[ignore = "isolated process: LOCAL=all FRESH_WAIT_MS=150"]
fn full_local_reads_never_use_initial_database() {
    assert!(*FULL_READS && !*SEQ_READS && FRESH_WAIT.is_some());
    assert!(matches!(guard_read_sql_fallback(), Err(Error::ReadFromOwner)));
}

#[test]
fn session_import_body_accepts_batches_and_the_old_single_form() {
    let batch: SessionImportBody = serde_json::from_str(
        r#"[{"logout":false,"user_id":"u","token_hash":"a","created_at_micros":5},{"logout":true,"user_id":"u","token_hash":"a"}]"#,
    )
    .unwrap();
    let SessionImportBody::Many(imports) = batch else {
        panic!("expected a batch");
    };
    assert_eq!(imports.len(), 2);
    assert_eq!(imports[0].created_at_micros, Some(5));
    assert!(imports[1].logout && imports[1].created_at_micros.is_none());
    let single: SessionImportBody =
        serde_json::from_str(r#"{"logout":false,"user_id":"u","token_hash":"b"}"#).unwrap();
    assert!(matches!(single, SessionImportBody::One(import) if import.token_hash == "b"));
}

#[test]
fn lookup_answer_without_time_still_parses() {
    let answer: LookupAnswer = serde_json::from_str(r#"{"user_id":"u"}"#).unwrap();
    assert_eq!(answer.user_id, "u");
    assert!(answer.created_at_micros.is_none());
}

// N1（時刻の規則）：最新の位置まで含む batch だけが持ち主の時刻を名乗り、上限で切った batch は名乗らない
#[test]
fn only_complete_batches_carry_the_owner_time() {
    let journal = journal();
    let start = journal.cursor();
    let before = chrono::Utc::now().timestamp_micros();
    journal.publish(change());
    let complete = journal.batch(&start, false, || unreachable!()).unwrap();
    assert_eq!(complete.changes.len(), 1);
    assert!(complete.as_of_micros.is_some_and(|as_of| as_of >= before));

    for _ in 0..BATCH_LIMIT {
        journal.publish(change());
    }
    let truncated = journal.batch(&start, false, || unreachable!()).unwrap();
    assert_eq!(truncated.changes.len(), BATCH_LIMIT);
    assert!(truncated.cursor.seq < journal.cursor().seq);
    assert_eq!(truncated.as_of_micros, None, "a partial batch must not claim freshness");

    let idle = journal.batch(&journal.cursor(), false, || unreachable!()).unwrap();
    assert!(idle.changes.is_empty());
    assert!(idle.as_of_micros.is_some(), "an empty batch at the head refreshes the owner time");
}

// N2・延長戦 15a：手元で返す画像の URL の検査は image_api と同じ書式だけを通し、ほかは持ち主へ（asia1 が 403 と失敗ログ）
#[test]
fn signed_image_query_accepts_only_the_image_api_format() {
    let sig = URL_SAFE_NO_PAD.encode([7u8; 32]);
    let future = chrono::Utc::now().timestamp() + 3600;
    let ok = format!("exp={future}&sig={sig}");
    assert_eq!(signed_image_query(Some(&ok)), Some((future, [7u8; 32])));
    // 順序は問わない
    assert!(signed_image_query(Some(&format!("sig={sig}&exp={future}"))).is_some());
    let past = chrono::Utc::now().timestamp() - 1;
    for bad in [
        format!("exp={past}&sig={sig}"),
        format!("exp=0{future}&sig={sig}"),
        format!("exp={future}&sig={sig}&x=1"),
        format!("exp={future}&exp={future}&sig={sig}"),
        format!("exp={future}&sig={}", URL_SAFE_NO_PAD.encode([7u8; 31])),
        format!("exp={future}&sig={sig}="),
        format!("exp={future}"),
    ] {
        assert_eq!(signed_image_query(Some(&bad)), None, "{bad}");
    }
    assert_eq!(signed_image_query(None), None);
}

// main 依頼（E469 europe1・E459 america1 の follow の止まり）：写真のような大きい batch は転送と解析で 3 秒を超え得る。
// 従来は poll 全体を LINK_TIMEOUT（3 秒）で打ち切り、負荷の高い間ずっと出し直していた
#[test]
fn large_or_unknown_bodies_and_reconnect_polls_get_the_snapshot_timeout() {
    assert_eq!(body_timeout(Some(10), false), LINK_TIMEOUT);
    assert_eq!(
        body_timeout(Some(LARGE_BATCH_BYTES), false),
        SNAPSHOT_TIMEOUT
    );
    assert_eq!(body_timeout(None, false), SNAPSHOT_TIMEOUT);
    assert_eq!(body_timeout(Some(10), true), SNAPSHOT_TIMEOUT);
    assert!(SNAPSHOT_TIMEOUT < POLL_TOTAL_TIMEOUT && POLL_TOTAL_TIMEOUT < FOLLOW_RESTART_AFTER);
}

/// 本体を `chunks` 回に分け、`gap` ずつ間を空けて送る HTTP/1.1 の待受（1 回だけ応答する）
async fn slow_server(body: Vec<u8>, chunks: usize, gap: Duration, declare: usize) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 4096];
        let _ = stream.read(&mut request).await;
        let head = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {declare}\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        let size = body.len().div_ceil(chunks);
        for part in body.chunks(size) {
            tokio::time::sleep(gap).await;
            if stream.write_all(part).await.is_err() {
                return;
            }
        }
        let _ = stream.flush().await;
        tokio::time::sleep(Duration::from_secs(60)).await;
    });
    format!("http://{addr}/_internal/state/changes")
}

fn large_batch() -> Vec<u8> {
    let user = crate::user::User {
        id: "alice".to_owned(),
        bio: "x".repeat(2 * LARGE_BATCH_BYTES),
        ..crate::user::User::default()
    };
    serde_json::to_vec(&Batch {
        cursor: Cursor {
            epoch: "e".to_owned(),
            seq: 1,
        },
        from: 0,
        snapshot: None,
        changes: vec![(
            1,
            Change::User {
                id: "alice".to_owned(),
                user: Some(user),
            },
        )],
        filtered: false,
        as_of_micros: None,
        synchronous_writes: false,
        synchronous_user_auth: false, blob_gc_nonce: None,
    })
    .unwrap()
}

fn client() -> Client<HttpConnector, Body> {
    Client::builder(TokioExecutor::new()).build_http()
}

fn get(uri: &str) -> Request {
    Request::builder().uri(uri).body(Body::empty()).unwrap()
}

#[tokio::test]
async fn a_large_batch_slower_than_the_link_timeout_still_arrives() {
    let body = large_batch();
    let len = body.len();
    // 4 秒かけて届く（従来の poll 全体 3 秒なら打ち切り）
    let uri = slow_server(body, 4, Duration::from_secs(1), len).await;
    let started = Instant::now();
    let batch = fetch_batch(&client(), get(&uri), false).await.unwrap();
    assert!(started.elapsed() > LINK_TIMEOUT);
    assert_eq!(batch.cursor.seq, 1);
    assert_eq!(batch.changes.len(), 1);
}

#[tokio::test]
async fn a_stalled_small_batch_is_still_cut_at_the_link_timeout() {
    // 小さい本体と言って止まる（途中で切れた接続）。従来どおり 3 秒で打ち切って出し直す
    let uri = slow_server(b"{".to_vec(), 1, Duration::from_millis(10), 100).await;
    let started = Instant::now();
    let Err(err) = fetch_batch(&client(), get(&uri), false).await else {
        panic!("a stalled body must time out");
    };
    assert!(err.to_string().contains("timed out"), "{err}");
    assert!(started.elapsed() >= LINK_TIMEOUT && started.elapsed() < SNAPSHOT_TIMEOUT);
}

// B：stream のフレームは chunk の切れ目に関係なく 1 つずつ取り出せる。長すぎる長さは拒む
#[test]
fn stream_frames_survive_arbitrary_chunk_boundaries() {
    let frames = [encode_frame(b"{\"a\":1}"), encode_frame(b""), encode_frame(&[b'x'; 300])];
    let wire: Vec<u8> = frames.iter().flat_map(|frame| frame.to_vec()).collect();
    for size in [1, 3, 4, 5, 7, 64, wire.len()] {
        let mut reader = FrameReader::default();
        let mut got = Vec::new();
        for chunk in wire.chunks(size) {
            reader.push(chunk).unwrap();
            while let Some(frame) = reader.next_frame().unwrap() {
                got.push(frame);
            }
        }
        assert_eq!(got.len(), 3, "chunk size {size}");
        assert_eq!(&got[0][..], b"{\"a\":1}");
        assert!(got[1].is_empty());
        assert_eq!(got[2].len(), 300);
    }
    let mut reader = FrameReader::default();
    reader
        .push(&((MAX_BATCH_BYTES + 1) as u32).to_be_bytes())
        .unwrap();
    assert!(reader.next_frame().is_err());
}

// B：到着時刻＋余裕以降の印だけが「その前に返った書き込みを含む」
#[test]
fn reads_wait_for_a_mark_at_or_after_their_arrival() {
    let arrived = 5_000_000;
    assert!(marked_after(Some(arrived + 1_000), arrived, 1_000, 0));
    assert!(!marked_after(Some(arrived + 999), arrived, 1_000, 0));
    assert!(!marked_after(Some(arrived - 85_000), arrived, 1_000, 0), "old N1 budget no longer passes");
    assert!(!marked_after(None, arrived, 0, 0), "a disconnected replica relays");
}

// N1′：持ち主が asia の書き込みを D 以上保留するなら、到着 − D ＋ 余裕以降の印でよい
#[test]
fn n1_reads_accept_a_mark_lag_behind_their_arrival() {
    let arrived = 5_000_000;
    let lag = 45_000;
    assert!(marked_after(Some(arrived - lag + 1_000), arrived, 1_000, lag));
    assert!(!marked_after(Some(arrived - lag + 999), arrived, 1_000, lag));
    assert!(!marked_after(Some(arrived - 85_000), arrived, 1_000, lag));
    assert!(!marked_after(None, arrived, 1_000, lag), "a disconnected replica still relays");
}

fn batch_frame(batch: &Batch) -> Vec<u8> {
    encode_frame(&serde_json::to_vec(batch).unwrap()).to_vec()
}

/// 偽の持ち主：stream の要求には chunked で `wire` を（`split` バイトずつ）流して閉じ、/ack には 204 を返す
async fn fake_owner(wire: Vec<u8>, split: usize) -> String {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let wire = wire.clone();
            tokio::spawn(async move {
                let mut request = vec![0u8; 8192];
                let Ok(n) = stream.read(&mut request).await else {
                    return;
                };
                let head = String::from_utf8_lossy(&request[..n]).into_owned();
                if head.starts_with("GET /_internal/state/ack") {
                    let _ = stream
                        .write_all(b"HTTP/1.1 204 No Content\r\nconnection: close\r\n\r\n")
                        .await;
                    return;
                }
                assert!(head.starts_with("GET /_internal/state/stream?replica=europe"), "{head}");
                let _ = stream
                    .write_all(b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\nconnection: close\r\n\r\n")
                    .await;
                for part in wire.chunks(split) {
                    let _ = stream
                        .write_all(format!("{:x}\r\n", part.len()).as_bytes())
                        .await;
                    let _ = stream.write_all(part).await;
                    let _ = stream.write_all(b"\r\n").await;
                    let _ = stream.flush().await;
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                let _ = stream.write_all(b"0\r\n\r\n").await;
            });
        }
    });
    format!("http://{addr}")
}

pub(crate) fn test_replica(origin: String) -> Arc<Replica> {
    test_replica_with_mode(origin, false)
}

fn test_replica_with_mode(origin: String, seq_reads: bool) -> Arc<Replica> {
    let db = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://test-only@127.0.0.1:1/unused")
        .unwrap();
    Arc::new(Replica {
        http: Client::builder(TokioExecutor::new()).build_http(),
        forward_origin: origin.clone(),
        origin,
        forward_host: HeaderValue::from_static("europe.isureal.internal"),
        name: "europe".to_owned(),
        region: "europe".to_owned(),
        seq_reads,
        token: HeaderValue::from_static("test-token"),
        state: Arc::new(crate::state::replication::replica_state_for_test()),
        progress: super::progress_lock(),
        recent_writes: Mutex::new(WriteBarriers::default()),
        ip_bans: crate::ip_ban_store::IpBanList::default(),
        ban_db: db,
        initial_rows: Mutex::new(HashMap::new()),
        acks: Mutex::new(super::AckBook::default()),
        applied: tokio::sync::Notify::new(),
        progressed: tokio::sync::Notify::new(),
        apply_gate: tokio::sync::Mutex::new(()),
        follow_generation: std::sync::atomic::AtomicU64::new(0),
        follow_beat: Mutex::new(Instant::now()),
        n1_guard: super::n1::LagGuard::new(0),
    })
}

async fn replica_with_session(origin: String) -> Arc<Replica> {
    replica_with_session_mode(origin, false).await
}

pub(super) async fn replica_with_session_mode(origin: String, seq_reads: bool) -> Arc<Replica> {
    let replica = test_replica_with_mode(origin, seq_reads);
    let cursor = |seq| Cursor { epoch: "writes".to_owned(), seq };
    replica.receive_batch(0, Batch {
        cursor: cursor(0),
        from: 0,
        snapshot: Some(crate::state::replication::empty_snapshot_for_test()),
        changes: Vec::new(),
        filtered: false,
        as_of_micros: None,
        synchronous_writes: seq_reads,
        synchronous_user_auth: false, blob_gc_nonce: None,
    }, &mut None).await.unwrap();
    replica.receive_batch(0, Batch {
        cursor: cursor(2),
        from: 0,
        snapshot: None,
        changes: vec![
            (1, Change::User {
                id: "alice".to_owned(),
                user: Some(crate::user::User {
                    id: "alice".to_owned(), username: "alice".to_owned(),
                    region: "europe".to_owned(), status: "active".to_owned(),
                    ..crate::user::User::default()
                }),
            }),
            (2, Change::Sessions {
                user_id: "alice".to_owned(),
                rows: vec![(hex::encode(sha2::Sha256::digest(b"test-token")),
                    serde_json::from_value(serde_json::json!({
                        "user_id": "alice", "created_at": chrono::Utc::now(),
                    })).unwrap())],
            }),
        ],
        filtered: false,
        as_of_micros: None,
        synchronous_writes: seq_reads,
        synchronous_user_auth: false, blob_gc_nonce: None,
    }, &mut None).await.unwrap();
    replica
}

#[tokio::test]
async fn blob_gc_nonce_follows_valid_batches_and_old_owners_clear_it() {
    let replica = replica_with_session("http://127.0.0.1:1".to_owned()).await;
    let nonce = uuid::Uuid::new_v4().to_string();
    let mut wire = serde_json::json!({
        "cursor": { "epoch": "writes", "seq": 2 }, "from": 2,
        "snapshot": null, "changes": [], "blob_gc_nonce": nonce,
    });
    let batch: Batch = serde_json::from_value(wire.clone()).unwrap();
    replica.receive_batch(0, batch, &mut None).await.unwrap();
    assert_eq!(replica.progress.read().await.blob_gc_nonce.as_deref(), Some(nonce.as_str()));
    wire["cursor"]["epoch"] = "wrong-epoch".into();
    wire["blob_gc_nonce"] = "must-not-be-applied".into();
    assert!(replica.receive_batch(0, serde_json::from_value(wire.clone()).unwrap(), &mut None).await.is_err());
    assert_eq!(replica.progress.read().await.blob_gc_nonce.as_deref(), Some(nonce.as_str()));
    wire["cursor"]["epoch"] = "writes".into();
    wire.as_object_mut().unwrap().remove("blob_gc_nonce");
    replica.receive_batch(0, serde_json::from_value(wire).unwrap(), &mut None).await.unwrap();
    assert!(replica.progress.read().await.blob_gc_nonce.is_none());
}

// EA：受け口の待ちは、手元の複製がその位置を当てた時点で起きる（世代が違えば上限まで待って false）
#[tokio::test]
async fn edge_wait_wakes_when_replica_applies_target() {
    let replica = replica_with_session("http://127.0.0.1:1".to_owned()).await;
    let cursor = |seq| Cursor { epoch: "writes".to_owned(), seq };
    assert!(replica.wait_applied_cursor(&cursor(2), Duration::from_millis(10)).await);
    let other = Cursor { epoch: "other".to_owned(), seq: 1 };
    assert!(!replica.wait_applied_cursor(&other, Duration::from_millis(30)).await);
    let waiter = {
        let replica = Arc::clone(&replica);
        tokio::spawn(async move { replica.wait_applied_cursor(&cursor(3), Duration::from_secs(5)).await })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(!waiter.is_finished());
    let started = Instant::now();
    replica.receive_batch(0, Batch {
        cursor: cursor(3),
        from: 2,
        snapshot: None,
        changes: vec![(3, Change::User {
            id: "bob".to_owned(),
            user: Some(crate::user::User {
                id: "bob".to_owned(), username: "bob".to_owned(),
                region: "europe".to_owned(), status: "active".to_owned(),
                ..crate::user::User::default()
            }),
        })],
        filtered: false,
        as_of_micros: None,
        synchronous_writes: false,
        synchronous_user_auth: false, blob_gc_nonce: None,
    }, &mut None).await.unwrap();
    assert!(waiter.await.unwrap());
    assert!(started.elapsed() < Duration::from_secs(1));
}

// 完了した書き込みの応答を、実際の proxy 経由で逆順に受け取る。
#[tokio::test]
async fn write_response_order_keeps_highest_required_cursor() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let app = axum::Router::new().route("/api/posts", axum::routing::post(|headers: HeaderMap| async move {
        let mut response = StatusCode::CREATED.into_response();
        response.headers_mut().insert("x-isureal-state-epoch", HeaderValue::from_static("writes"));
        response.headers_mut().insert("x-isureal-state-seq", headers["x-test-seq"].clone());
        response
    }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap(); });
    let replica = replica_with_session(origin).await;
    for seq in [200, 100] {
        let request = Request::builder().method(Method::POST).uri("/api/posts")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .header("x-test-seq", seq.to_string()).body(Body::empty()).unwrap();
        assert_eq!(replica.proxy(request).await.unwrap().status(), StatusCode::CREATED);
    }
    let mut headers = HeaderMap::new();
    headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer test-token"));
    let applied = Cursor { epoch: "writes".to_owned(), seq: 150 };
    server.abort();
    assert!(!replica.caught_up_for(&headers, &applied), "seq=200 is still unapplied");
}

#[tokio::test]
async fn write_response_epoch_mismatch_is_not_caught_up() {
    let replica = replica_with_session("http://127.0.0.1:1".to_owned()).await;
    replica.recent_writes.lock().unwrap().remember("Bearer test-token".to_owned(), Some(Cursor {
        epoch: "next-epoch".to_owned(), seq: 1,
    }));
    let mut headers = HeaderMap::new();
    headers.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer test-token"));
    assert!(!replica.caught_up_for(&headers, &Cursor { epoch: "writes".to_owned(), seq: 500 }));
}

// B：stream の写真・差分・印を順に当て、印で as_of が進み、途切れたら Err で抜ける（follow は張り直す）
#[tokio::test]
async fn follow_stream_applies_snapshot_changes_and_marks_then_reports_the_end() {
    let cursor = |seq| Cursor {
        epoch: "stream-epoch".to_owned(),
        seq,
    };
    let mut wire = batch_frame(&Batch {
        cursor: cursor(0),
        from: 0,
        snapshot: Some(crate::state::replication::empty_snapshot_for_test()),
        changes: Vec::new(),
        filtered: false,
        as_of_micros: Some(100),
        synchronous_writes: false,
        synchronous_user_auth: false, blob_gc_nonce: None,
    });
    wire.extend(batch_frame(&Batch {
        cursor: cursor(1),
        from: 0,
        snapshot: None,
        changes: vec![(
            1,
            Change::User {
                id: "alice".to_owned(),
                user: Some(crate::user::User {
                    id: "alice".to_owned(),
                    username: "alice".to_owned(),
                    status: "active".to_owned(),
                    ..crate::user::User::default()
                }),
            },
        )],
        filtered: false,
        as_of_micros: Some(200),
        synchronous_writes: false,
        synchronous_user_auth: false, blob_gc_nonce: None,
    }));
    // 印（位置は進まない、as_of だけ）
    wire.extend(batch_frame(&Batch {
        cursor: cursor(1),
        from: 1,
        snapshot: None,
        changes: Vec::new(),
        filtered: false,
        as_of_micros: Some(300),
        synchronous_writes: false,
        synchronous_user_auth: false, blob_gc_nonce: None,
    }));
    let replica = test_replica(fake_owner(wire, 7).await);
    let mut disconnected = Some(Instant::now());
    let Err(err) = replica.follow_stream(0, &mut disconnected).await else {
        panic!("the stream ends");
    };
    assert!(err.to_string().contains("ended"), "{err}");
    assert!(disconnected.is_none(), "reconnection is recorded");
    let progress = replica.progress.read().await;
    assert_eq!(progress.cursor, cursor(1));
    assert_eq!(progress.as_of_micros, Some(300));
    drop(progress);
    assert!(replica.state.user("alice").is_some());
}

// B：見張りが世代を上げたら、古い follow は当てずに抜ける
#[tokio::test]
async fn an_outdated_follower_stops_without_applying() {
    let wire = batch_frame(&Batch {
        cursor: Cursor {
            epoch: "e".to_owned(),
            seq: 0,
        },
        from: 0,
        snapshot: Some(crate::state::replication::empty_snapshot_for_test()),
        changes: Vec::new(),
        filtered: false,
        as_of_micros: Some(1),
        synchronous_writes: false,
        synchronous_user_auth: false, blob_gc_nonce: None,
    });
    let replica = test_replica(fake_owner(wire, 64).await);
    replica
        .follow_generation
        .store(1, std::sync::atomic::Ordering::Release);
    assert!(replica.follow_stream(0, &mut None).await.is_ok());
    assert_eq!(replica.progress.read().await.cursor, Cursor::default());
}

// A1：ISUREAL_STATE_REPLICAS は「名前」か「名前:地域」。重複した名前・不正な文字は拒む
#[test]
fn replica_list_accepts_names_with_regions() {
    assert_eq!(
        parse_replicas("europe,america,asia2:asia").unwrap(),
        [
            ("europe".to_owned(), "europe".to_owned()),
            ("america".to_owned(), "america".to_owned()),
            ("asia2".to_owned(), "asia".to_owned()),
        ]
    );
    assert!(parse_replicas("europe,europe:asia").is_err());
    assert!(parse_replicas("asia2:").is_err());
    assert!(parse_replicas("asia 2:asia").is_err());
}

// A1：取り消しは利用者の地域の複製（asia の利用者なら asia2）を待つ。地域の複製が無ければ待たない
#[tokio::test(start_paused = true)]
async fn region_waits_follow_the_replica_region_not_its_name() {
    let mut journal = Journal::new(
        ["europe".to_owned(), "america".to_owned(), "asia2".to_owned()],
        HeaderValue::from_static("test-only-not-a-deployment-token-0000"),
    );
    journal.regions = parse_replicas("europe,america,asia2:asia")
        .unwrap()
        .into_iter()
        .collect();
    journal.publish(change());
    let target = journal.cursor();
    assert!(journal.acknowledge("europe", &target));
    assert!(journal.acknowledge("america", &target));
    // asia2 が当てるまで asia の待ちは終わらない
    assert!(!journal.wait_region_applied("asia", Duration::from_millis(100)).await);
    assert!(journal.wait_region_applied("europe", Duration::from_millis(100)).await);
    // 名前の asia2 は地域ではない（その地域の複製は無い＝待たない）
    assert!(journal.wait_region_applied("asia2", Duration::from_millis(100)).await);
    assert!(journal.acknowledge("asia2", &target));
    assert!(journal.wait_region_applied("asia", Duration::from_millis(100)).await);
}

// E486 の調べ：門を持って処理中の要求は記録に載り、終われば消える
#[test]
fn gate_holders_are_listed_while_requests_hold_the_gate() {
    let holder = GateHolder::new(&Method::GET, &Uri::from_static("/api/feeds/public-e486-test"));
    let (_, oldest) = gate_holders(usize::MAX);
    assert_eq!(
        oldest.iter().any(|line| line.starts_with("GET /api/feeds/public-e486-test ")),
        cfg!(feature = "measure"),
        "request diagnostics are recorded only in a measurement build",
    );
    drop(holder);
    let (_, oldest) = gate_holders(usize::MAX);
    assert!(!oldest.iter().any(|line| line.contains("public-e486-test")));
}

// E610/E616：handler 前の未完了本文でも門を保持する。停止段階を区別する。
#[tokio::test(start_paused = true)]
async fn idle_post_body_finishes_before_initialize_deadline_and_reports_body_stage() {
    use axum::extract::FromRequest;
    use bytes::Bytes;

    let journal = journal();
    let reader = journal.requests.read().await;
    let holder = GateHolder::new(&Method::POST, &Uri::from_static("/api/posts"));
    let stage = holder.1.clone();
    assert_eq!(stage.is_some(), cfg!(feature = "measure"));
    let (sender, receiver) = tokio::sync::mpsc::channel::<Bytes>(1);
    let stream = futures_util::stream::unfold(receiver, |mut receiver| async move {
        receiver.recv().await.map(|bytes| (Ok::<_, std::io::Error>(bytes), receiver))
    });
    let req = Request::builder().method(Method::POST).uri("/api/posts")
        .body(Body::from_stream(stream)).unwrap();
    let binding = crate::bind::Bind::<crate::post_api::CreatePostRequest>::from_request(req, &());
    let mut binding = Box::pin(async {
        match stage.clone() {
            Some(stage) => REQUEST_STAGE.scope(stage, binding).await,
            None => binding.await,
        }
    });
    assert!(futures_util::poll!(&mut binding).is_pending());
    if let Some(stage) = &stage {
        assert_eq!(stage.lock().unwrap().0, "body");
        assert!(!gate_holders_older_than(usize::MAX, Duration::from_secs(30))
            .1.iter().any(|line| line.contains("stage=body")));
        GATE_HOLDERS[holder.0 as usize % GATE_SHARDS]
            .lock().unwrap().get_mut(&holder.0).unwrap().started =
            Instant::now() - Duration::from_secs(31);
        assert!(gate_holders_older_than(usize::MAX, Duration::from_secs(30))
            .1.iter().any(|line| line.contains("stage=body")));
        assert!(gate_holders(usize::MAX).1.iter().any(|line| {
            line.starts_with("POST /api/posts ") && line.contains("stage=body")
        }));
    }
    assert!(journal.requests.try_write().is_err(), "initialize waits while the body is pending");
    // 接続が残り EOF が来なくても、副作用前の受信だけを60秒idleで終える。
    match tokio::time::timeout(Duration::from_secs(61), &mut binding).await {
        Ok(Err(error)) => assert_eq!(error.into_response().status(), StatusCode::REQUEST_TIMEOUT),
        _ => panic!("an idle POST must finish with 408 within 61 seconds"),
    }
    drop(sender);
    drop(holder);
    drop(reader);
    assert!(journal.requests.try_write().is_ok());
}

// E486 の調べ：初期化の門は、門を持つ読み手が放したら取れる（待つ間は記録を出すだけで、順番は変えない）
#[tokio::test(start_paused = true)]
async fn initialize_gate_is_acquired_once_readers_release() {
    let journal = Arc::new(journal());
    let reader = journal.requests.read().await;
    let waiter = {
        let journal = Arc::clone(&journal);
        tokio::spawn(async move {
            let _gate = acquire_initialize_gate(&journal).await;
        })
    };
    tokio::time::sleep(Duration::from_millis(2_500)).await;
    assert!(!waiter.is_finished(), "the writer waits for the reader");
    drop(reader);
    tokio::time::timeout(Duration::from_secs(1), waiter)
        .await
        .unwrap()
        .unwrap();
}

// E802 の 401：枠が埋まっていても上限までは待って問い合わせる（従来の try_acquire は即座に諦めて 401 にした）
#[tokio::test]
async fn lookup_waits_for_a_freed_permit_within_the_deadline() {
    let permits = Arc::new(tokio::sync::Semaphore::new(1));
    let held = Arc::clone(&permits).acquire_owned().await.unwrap();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        drop(held);
    });
    let outcome = bounded_lookup(&permits, Duration::from_secs(2), || async {
        Some(("u".to_owned(), None))
    })
    .await;
    assert_eq!(outcome, LookupOutcome::Answered(Some(("u".to_owned(), None))));
}

#[tokio::test]
async fn lookup_gives_up_as_busy_when_no_permit_frees_in_time() {
    let permits = tokio::sync::Semaphore::new(1);
    let _held = permits.acquire().await.unwrap();
    let started = Instant::now();
    let outcome = bounded_lookup(&permits, Duration::from_millis(80), || async {
        unreachable!("must not ask without a permit")
    })
    .await;
    assert_eq!(outcome, LookupOutcome::Busy);
    assert!(started.elapsed() < Duration::from_secs(1));
}

// implementer の指摘：本文が止まった複製が枠を持ち続けない（従来はヘッダだけ打ち切り、本文の読み取りは無期限）
#[tokio::test]
async fn lookup_does_not_hang_on_a_stalled_body_and_uses_the_other_replica() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    async fn serve(reply: &'static [u8], stall: bool) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let _ = socket.read(&mut buf).await;
                    let _ = socket.write_all(reply).await;
                    if stall {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                    }
                });
            }
        });
        format!("http://{addr}")
    }
    let stalled = serve(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\n\r\n{\"user_id\"", true).await;
    let good = serve(
        b"HTTP/1.1 200 OK\r\ncontent-length: 15\r\nconnection: close\r\n\r\n{\"user_id\":\"u\"}",
        false,
    )
    .await;
    let http: Client<HttpConnector, Body> = Client::builder(TokioExecutor::new()).build_http();
    let token = HeaderValue::from_static("test-only-not-a-deployment-token-0000");
    let hash = "a".repeat(64);
    let started = Instant::now();
    let found = tokio::time::timeout(
        Duration::from_secs(5),
        lookup_replicas(&http, &[stalled.clone(), good], &token, &hash, Duration::from_millis(200)),
    )
    .await
    .expect("a stalled body must be cut off by the per-ask limit");
    assert_eq!(found, Some(("u".to_owned(), None)));
    assert!(
        started.elapsed() < Duration::from_millis(150),
        "the answering replica must not wait for the stalled one"
    );
    let none = tokio::time::timeout(
        Duration::from_secs(5),
        lookup_replicas(&http, &[stalled], &token, &hash, Duration::from_millis(200)),
    )
    .await
    .expect("a stalled body alone must also end");
    assert_eq!(none, None);
}

// 初期の画像の行は 1 回引いたら覚えて SQL を省く。DB の失敗は覚えず、次の要求でもう一度引く（返さない側＝中継）
#[tokio::test]
async fn initial_image_rows_are_remembered_but_db_failures_are_not() {
    let replica = test_replica("http://127.0.0.1:1".to_owned());
    let unreachable = sqlx::postgres::PgPoolOptions::new()
        .acquire_timeout(Duration::from_millis(200))
        .connect_lazy("postgres://test-only@127.0.0.1:1/unused")
        .unwrap();
    let remembered = "00000000-0000-4000-8000-000000000001";
    replica.initial_rows.lock().unwrap().insert(
        remembered.into(),
        Arc::new(InitialImageRow::Post {
            post_id: "p1".to_owned(),
            author_id: "alice".to_owned(),
        }),
    );
    let row = replica
        .initial_image_row(&unreachable, remembered)
        .await
        .expect("a remembered row needs no SQL");
    assert_eq!(
        *row,
        InitialImageRow::Post {
            post_id: "p1".to_owned(),
            author_id: "alice".to_owned(),
        }
    );
    let unknown = "00000000-0000-4000-8000-000000000002";
    assert!(replica.initial_image_row(&unreachable, unknown).await.is_none());
    assert!(!replica.initial_rows.lock().unwrap().contains_key(unknown));
}

#[test]
fn edge_frontend_passes_local_reads_to_the_replica_only_with_full_reads() {
    // 採用構成（REPLICA_LOCAL=history・未設定）では直受けの振り分けは変わらない：読みも持ち主へ直接
    assert!(!edge_local_read(&Method::GET, "/api/feeds/friends"));
    assert!(!edge_local_read(&Method::GET, "/api/posting-window/current"));
    // B（REPLICA_LOCAL=all）で直受けが複製へ渡すのは local_read の GET だけ
    for path in [
        "/api/me",
        "/api/users",
        "/api/posting-window/current",
        "/api/posts/me/current",
        "/api/feeds/friends",
        "/api/feeds/public",
        "/api/feeds/friends-of-friends",
        "/api/feeds/following",
        "/api/users/00000000-0000-4000-8000-000000000001",
        "/api/posts/00000000-0000-4000-8000-000000000001",
    ] {
        assert!(local_read(&Method::GET, path), "{path}");
    }
    assert!(!local_read(&Method::GET, "/api/notifications"));
    assert!(!local_read(&Method::GET, "/api/relationships/following"));
    assert!(!local_read(&Method::POST, "/api/friend-requests"));
    assert!(!local_read(&Method::PATCH, "/api/me"));
}

#[test]
fn fresh_user_write_narrows_only_strict_all_waits_when_enabled() {
    let mark = FreshUserWrite { region: "europe".to_owned() };
    let all = || Some(AuthWait { scope: WaitScope::All, strict: true });
    let narrowed = narrow_fresh_wait(all(), Some(&mark), true).unwrap();
    assert!(narrowed.strict && matches!(&narrowed.scope, WaitScope::Region(r) if r == "europe"));
    assert!(matches!(narrow_fresh_wait(all(), Some(&mark), false).unwrap().scope, WaitScope::All));
    assert!(matches!(narrow_fresh_wait(all(), None, true).unwrap().scope, WaitScope::All));
    let region = Some(AuthWait { scope: WaitScope::Region("asia".to_owned()), strict: true });
    assert!(matches!(&narrow_fresh_wait(region, Some(&mark), true).unwrap().scope, WaitScope::Region(r) if r == "asia"));
    assert!(narrow_fresh_wait(None, Some(&mark), true).is_none());
}
