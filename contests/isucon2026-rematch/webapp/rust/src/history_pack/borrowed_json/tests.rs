use super::*;
use crate::replica::{Batch, Cursor};
use crate::state::OwnerState;
use crate::state::replication::{Change, empty_snapshot_for_test, replica_state_for_test};

fn day(day: u32) -> NaiveDate {
    NaiveDate::from_ymd_opt(2026, 2, day).unwrap()
}

fn user(id: u128) -> User {
    User {
        id: uuid_text(id),
        username: format!("u{id}"),
        display_name: "名前\n\"\\\t".into(),
        bio: "プロフィール\u{0000}".into(),
        status: "active".into(),
        region: "asia".into(),
        account_type: "personal".into(),
        secret_key_hash: "a1".repeat(32),
        profile_image_id: Some(uuid_text(id + 300_000)),
        ..Default::default()
    }
}

fn apply(state: &OwnerState, cursor: &mut Cursor, changes: Vec<Change>, reset: bool) {
    if reset {
        *cursor = state
            .apply_replication(
                cursor,
                Batch {
                    cursor: Cursor {
                        epoch: format!("epoch-{}", cursor.seq),
                        seq: 0,
                    },
                    from: 0,
                    snapshot: Some(empty_snapshot_for_test()),
                    changes: vec![],
                    filtered: true,
                    as_of_micros: None,
                    synchronous_writes: false,
                    synchronous_user_auth: false,
                    blob_gc_nonce: None,
                },
            )
            .unwrap();
    }
    let old = cursor.clone();
    let seq = old.seq;
    *cursor = state
        .apply_replication(
            &old,
            Batch {
                cursor: Cursor {
                    epoch: old.epoch.clone(),
                    seq: seq + changes.len() as u64,
                },
                from: seq,
                snapshot: None,
                changes: changes
                    .into_iter()
                    .enumerate()
                    .map(|(i, c)| (seq + i as u64 + 1, c))
                    .collect(),
                filtered: true,
                as_of_micros: None,
                synchronous_writes: false,
                synchronous_user_auth: false,
                blob_gc_nonce: None,
            },
        )
        .unwrap();
}

fn fixture(count: usize, interactions: usize) -> (Loaded, OwnerState, Cursor) {
    let mut builder = Builder::default();
    let visibility = builder.symbol("friends_of_friends").unwrap();
    let location = builder.symbol("coordinates").unwrap();
    let reaction_type = builder.symbol("instant").unwrap();
    let text = builder
        .string(Some("本文\"\\\n\t\r\u{0000}日本語🌏"))
        .unwrap();
    let none = builder.string(None).unwrap();
    let pack = builder.pack_mut();
    for i in 0..interactions {
        pack.realmojis.push(RealmojiRecord {
            id: i as u128 + 100_000,
            image: i as u128 + 200_000,
            reactor: if i % 3 == 0 { 9 } else { 7 },
            created_at: 1_700_000_000_123_456 + i as i64,
            reaction_type,
        });
        pack.comments.push(CommentRecord {
            id: i as u128 + 400_000,
            author: if i % 3 == 0 { 9 } else { 7 },
            body: text,
            created_at: 1_700_000_000_654_321 + i as i64,
        });
    }
    for i in 0..count {
        let time = 1_700_000_000_123_456 + (i / 2) as i64 * 10_000_000;
        pack.posts.push(PostRecord {
            id: i as u128 + 1000,
            window: 500,
            image: i as u128 + 500_000,
            posted_at: time,
            on_time_deadline: time + [2_000_000, 0, -3_500_000][i % 3],
            date: date_days(day((i % 28) as u32 + 1)),
            visibility,
            location_kind: location,
            latitude: if i % 2 == 0 { f64::NAN } else { -0.0 },
            longitude: 131.2345,
            locality: if i % 2 == 0 { text } else { none },
            caption: text,
            realmojis: Span {
                start: 0,
                len: interactions as u32,
            },
            comments: Span {
                start: 0,
                len: interactions as u32,
            },
        });
    }
    pack.authors.push(AuthorRecord {
        author: 42,
        posts: Span {
            start: 0,
            len: count as u32,
        },
    });
    let state = replica_state_for_test();
    let mut cursor = Cursor::default();
    apply(
        &state,
        &mut cursor,
        [42, 7]
            .map(|id| Change::User {
                id: uuid_text(id),
                user: Some(user(id)),
            })
            .to_vec(),
        true,
    );
    (Loaded::new(builder.finish()), state, cursor)
}

fn unique_users(loaded: &mut Loaded, state: &OwnerState, cursor: &mut Cursor) {
    let reactions = std::mem::take(&mut loaded.pack.realmojis);
    let comments = std::mem::take(&mut loaded.pack.comments);
    let mut changes = Vec::new();
    let mut next = 1_000_000;
    for post in &mut loaded.pack.posts {
        post.realmojis.start = loaded.pack.realmojis.len() as u32;
        post.comments.start = loaded.pack.comments.len() as u32;
        for record in &reactions {
            let mut record = *record;
            record.reactor = next;
            changes.push(Change::User {
                id: uuid_text(next),
                user: Some(user(next)),
            });
            next += 1;
            loaded.pack.realmojis.push(record);
        }
        for record in &comments {
            let mut record = *record;
            record.author = next;
            changes.push(Change::User {
                id: uuid_text(next),
                user: Some(user(next)),
            });
            next += 1;
            loaded.pack.comments.push(record);
        }
    }
    apply(state, cursor, changes, false);
}

#[tokio::test]
async fn every_interaction_can_have_a_distinct_current_user() {
    let (mut loaded, state, mut cursor) = fixture(20, 3);
    unique_users(&mut loaded, &state, &mut cursor);
    same(&loaded, &state, day(1), day(28), None);
}

#[tokio::test]
#[ignore = "isolated process: BORROWED_JSON=0 or 1; installs synthetic owner and history pack; no DB"]
async fn handlers_keep_authentication_region_pagination_and_logout() {
    use crate::session_log::Record;
    use axum::{
        Router,
        body::{Body, to_bytes},
        http::Request,
        middleware::from_fn_with_state,
        routing::get,
    };
    use sha2::{Digest, Sha256};
    use std::sync::Arc;
    use tower::ServiceExt;

    assert!(!crate::config::state_owner_wanted());
    assert_eq!(
        *ENABLED,
        std::env::var("ISUREAL_HISTORY_PACK_BORROWED_JSON").as_deref() == Ok("1")
    );
    let (loaded, _, _) = fixture(3, 3);
    assert!(LOADED.set(loaded).is_ok());
    let db = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://test-only@127.0.0.1:1/unused")
        .unwrap();
    let state = crate::state::replication::enable_replica(db.clone()).await;
    let mut cursor = Cursor::default();
    apply(
        state,
        &mut cursor,
        [42, 7]
            .map(|id| Change::User {
                id: uuid_text(id),
                user: Some(user(id)),
            })
            .to_vec(),
        true,
    );
    let h = Arc::new(crate::context::HandlerContext {
        db,
        config: crate::config::Config {
            region: "asia".into(),
            db_host: "127.0.0.1".into(),
            db_port: "1".into(),
            db_user: "test-only".into(),
            db_password: String::new(),
            db_name: "unused".into(),
            log_level: "error".into(),
        },
        ip_bans: crate::ip_ban_store::IpBanList::default(),
        window_version: tokio::sync::watch::channel(0).1,
    });
    let app = Router::new()
        .route(
            "/api/memories",
            get(crate::memory_api::get_memories_handler),
        )
        .route(
            "/api/memories/{date}",
            get(crate::memory_api::get_memories_by_date_handler),
        )
        .route_layer(from_fn_with_state(
            h.clone(),
            crate::region::region_middleware,
        ))
        .route_layer(from_fn_with_state(
            (h.clone(), true),
            crate::session::session_middleware,
        ))
        .with_state(h);
    async fn request(app: &Router, uri: &str, authenticated: bool) -> (StatusCode, Vec<u8>) {
        let mut req = Request::builder().uri(uri);
        if authenticated {
            req = req.header("authorization", "Bearer synthetic-history-session");
        }
        let response = app
            .clone()
            .oneshot(req.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        (
            status,
            to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap()
                .to_vec(),
        )
    }
    let token_hash = hex::encode(Sha256::digest(b"synthetic-history-session"));
    let login = || {
        state.mirror_session_record(Record::Login {
            user_id: uuid_text(42),
            token_hash: token_hash.clone(),
            created_at: Utc::now(),
        })
    };
    let month = "/api/memories?month=2026-02";
    assert_eq!(
        request(&app, month, false).await.0,
        StatusCode::UNAUTHORIZED
    );
    login();
    for (uri, start, end) in [
        (month, day(1), NaiveDate::from_ymd_opt(2026, 3, 1).unwrap()),
        ("/api/memories/2026-02-02", day(2), day(3)),
    ] {
        let (status, body) = request(&app, uri, true).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            body,
            old_bytes(super::loaded().unwrap(), state, start, end, None).unwrap()
        );
    }
    for uri in [
        "/api/memories?month=invalid",
        "/api/memories/2026-02-30",
        "/api/memories?month=2026-02&beforeId=x",
    ] {
        assert_eq!(request(&app, uri, true).await.0, StatusCode::BAD_REQUEST);
    }
    let mut moved = user(42);
    moved.region = "europe".into();
    apply(
        state,
        &mut cursor,
        vec![Change::User {
            id: moved.id.clone(),
            user: Some(moved),
        }],
        false,
    );
    assert_eq!(request(&app, month, true).await.0, StatusCode::FORBIDDEN);
    apply(
        state,
        &mut cursor,
        vec![Change::User {
            id: uuid_text(42),
            user: Some(user(42)),
        }],
        false,
    );
    state.mirror_session_record(Record::Logout {
        user_id: uuid_text(42),
        token_hash,
    });
    assert_eq!(request(&app, month, true).await.0, StatusCode::UNAUTHORIZED);
}

fn old_bytes(
    loaded: &Loaded,
    state: &OwnerState,
    start: NaiveDate,
    end: NaiveDate,
    before: Option<(i64, u128)>,
) -> Option<Vec<u8>> {
    let (at, id) = before.map_or((None, String::new()), |(time, id)| {
        (Some(micros_time(time)), uuid_text(id))
    });
    let body = memories_from(loaded, state, &uuid_text(42), start, end, at, &id)?;
    let capacity = body
        .items
        .iter()
        .fold(128usize, |n, item| {
            n.saturating_add(1024)
                .saturating_add((item.comments.len() + item.realmojis.len()) * 512)
        })
        .min(64 * 1024);
    let mut bytes = Vec::with_capacity(capacity);
    serde_json::to_writer(&mut bytes, &body).unwrap();
    bytes.push(b'\n');
    Some(bytes)
}

fn new_bytes(
    loaded: &Loaded,
    state: &OwnerState,
    start: NaiveDate,
    end: NaiveDate,
    before: Option<(i64, u128)>,
) -> Option<Vec<u8>> {
    let (at, id) = before.map_or((None, String::new()), |(time, id)| {
        (Some(micros_time(time)), uuid_text(id))
    });
    let body = prepare(loaded, state, &uuid_text(42), start, end, at, &id)?;
    let mut bytes = Vec::with_capacity(body.capacity);
    serde_json::to_writer(&mut bytes, &body).unwrap();
    bytes.push(b'\n');
    Some(bytes)
}

fn same(
    loaded: &Loaded,
    state: &OwnerState,
    start: NaiveDate,
    end: NaiveDate,
    before: Option<(i64, u128)>,
) {
    let old = old_bytes(loaded, state, start, end, before);
    let new = new_bytes(loaded, state, start, end, before);
    assert_eq!(old.is_some(), new.is_some(), "fallback decision");
    if let (Some(old), Some(new)) = (old, new) {
        let first = old
            .iter()
            .zip(&new)
            .position(|(a, b)| a != b)
            .unwrap_or(old.len().min(new.len()));
        assert!(
            old == new,
            "JSON byte mismatch at {first}: old {:?}, new {:?}",
            String::from_utf8_lossy(&old[first.saturating_sub(30)..old.len().min(first + 80)]),
            String::from_utf8_lossy(&new[first.saturating_sub(30)..new.len().min(first + 80)])
        );
    }
}

#[tokio::test]
async fn borrowed_pages_match_owned_bytes_limits_cursor_mmap_and_headers() {
    let end = NaiveDate::from_ymd_opt(2026, 3, 1).unwrap();
    for count in [0, 1, 49, 50, 51, 52, 80] {
        for interactions in [0, 3, 79] {
            let (loaded, state, _) = fixture(count, interactions);
            let path = super::super::tests::write_temp(&loaded.pack);
            let mapped = Loaded::read_mapped_records(&path).unwrap();
            for source in [&loaded, &mapped] {
                let mut before = None;
                loop {
                    same(source, &state, day(1), end, before);
                    let indices = source.select(42, day(1), end, before);
                    if indices.len() <= PAGE_SIZE {
                        break;
                    }
                    let last = source.post_record(indices[PAGE_SIZE - 1]);
                    before = Some((last.posted_at, last.id));
                }
                same(source, &state, day(2), day(3), None);
                same(
                    source,
                    &state,
                    day(1),
                    end,
                    Some((1_700_000_000_123_456, 1001)),
                );
                assert!(prepare(source, &state, "bad-id", day(1), end, None, "").is_none());
                assert!(
                    prepare(
                        source,
                        &state,
                        &uuid_text(42),
                        day(1),
                        end,
                        Some(micros_time(0)),
                        "bad-cursor"
                    )
                    .is_none()
                );
            }
            let page = prepare(&loaded, &state, &uuid_text(42), day(1), end, None, "").unwrap();
            let response =
                crate::response::json_with_capacity(StatusCode::OK, &page, page.capacity).unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            assert_eq!(
                response.headers()[axum::http::header::CONTENT_TYPE],
                "application/json"
            );
            let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                .await
                .unwrap();
            assert_eq!(
                bytes.as_ref(),
                old_bytes(&loaded, &state, day(1), end, None).unwrap()
            );
            if count > 0 && interactions == 79 {
                let json: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
                assert_eq!(json["items"][0]["comments"].as_array().unwrap().len(), 50);
                assert_eq!(json["items"][0]["realmojis"].as_array().unwrap().len(), 50);
            }
            std::fs::remove_file(path).unwrap();
        }
    }
}

#[tokio::test]
async fn borrowed_pages_recheck_users_deletions_changes_and_snapshot_reset() {
    let (loaded, state, mut cursor) = fixture(3, 3);
    let end = NaiveDate::from_ymd_opt(2026, 3, 1).unwrap();
    let original = new_bytes(&loaded, &state, day(1), end, None).unwrap();
    for id in [7, 42] {
        let mut updated = user(id);
        updated.display_name = "新しい名前".into();
        updated.bio = "updated".into();
        updated.profile_image_id = Some(uuid_text(id + 600_000));
        updated.secret_key_hash = "a2".repeat(32);
        apply(
            &state,
            &mut cursor,
            vec![Change::User {
                id: updated.id.clone(),
                user: Some(updated),
            }],
            false,
        );
        same(&loaded, &state, day(1), end, None);
        assert_ne!(
            new_bytes(&loaded, &state, day(1), end, None).unwrap(),
            original
        );
        apply(
            &state,
            &mut cursor,
            vec![Change::User {
                id: uuid_text(id),
                user: None,
            }],
            false,
        );
        same(&loaded, &state, day(1), end, None);
    }
    apply(
        &state,
        &mut cursor,
        vec![Change::User {
            id: uuid_text(42),
            user: Some(user(42)),
        }],
        true,
    );
    same(&loaded, &state, day(1), end, None);
    apply(
        &state,
        &mut cursor,
        vec![Change::Post {
            id: uuid_text(1001),
            post: None,
            gone: true,
        }],
        false,
    );
    same(&loaded, &state, day(1), end, None);
    assert!(new_bytes(&loaded, &state, day(1), end, None).is_none());
    apply(
        &state,
        &mut cursor,
        vec![Change::User {
            id: uuid_text(42),
            user: Some(user(42)),
        }],
        true,
    );
    assert!(new_bytes(&loaded, &state, day(1), end, None).is_some());
    apply(
        &state,
        &mut cursor,
        vec![
            Change::Date(day(3)),
            Change::Counts {
                author: uuid_text(42),
                rows: vec![(day(3), (1, 0))],
            },
        ],
        false,
    );
    assert!(new_bytes(&loaded, &state, day(1), end, None).is_none());
    same(&loaded, &state, day(1), day(2), None);
}

#[tokio::test]
#[ignore = "manual release comparison; synthetic history, no DB or network"]
async fn compare_borrowed_pages() {
    let end = NaiveDate::from_ymd_opt(2026, 3, 1).unwrap();
    for (posts, interactions, unique) in [
        (0, 0, false),
        (1, 0, false),
        (20, 0, false),
        (20, 3, false),
        (20, 3, true),
        (50, 79, false),
    ] {
        let (mut loaded, state, mut cursor) = fixture(posts, interactions);
        if unique {
            unique_users(&mut loaded, &state, &mut cursor);
        }
        same(&loaded, &state, day(1), end, None);
        let run = |new| {
            let started = std::time::Instant::now();
            for _ in 0..1000 {
                std::hint::black_box(if new {
                    new_bytes(&loaded, &state, day(1), end, None)
                } else {
                    old_bytes(&loaded, &state, day(1), end, None)
                });
            }
            started.elapsed().as_nanos() / 1000
        };
        run(false);
        run(true);
        for pair in 0..5 {
            let (old, new) = if pair % 2 == 0 {
                (run(false), run(true))
            } else {
                let new = run(true);
                (run(false), new)
            };
            eprintln!(
                "history_json posts={posts} interactions={interactions} unique={unique} pair={pair} owned_ns={old} borrowed_ns={new}"
            );
        }
    }
}
