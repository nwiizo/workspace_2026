use super::*;
use axum::Router;
use axum::routing::{get, post};

const KEY: &str = "test-pack-remote-key-0123456789abcdef";
const ID: &str = "00000000-0000-4000-8000-000000000001";

#[test]
fn frames_are_complete_ordered_and_match_local_lengths() {
    let mut wire = Vec::new();
    wire.extend_from_slice(&3u32.to_be_bytes());
    wire.extend_from_slice(b"one");
    wire.extend_from_slice(&u32::MAX.to_be_bytes());
    wire.extend_from_slice(&3u32.to_be_bytes());
    wire.extend_from_slice(b"two");
    let entries = [(ID, 3), (ID, 5), (ID, 3)];
    let body = Bytes::from(wire);
    let decoded = decode_batch(body.clone(), &entries).unwrap();
    assert_eq!(decoded[0].as_ref().unwrap(), b"one".as_slice());
    assert!(decoded[1].is_none());
    assert_eq!(decoded[2].as_ref().unwrap(), b"two".as_slice());
    assert_eq!(decoded[0].as_ref().unwrap().as_ptr(), body[4..].as_ptr());
    for end in 0..body.len() {
        assert!(decode_batch(body.slice(..end), &entries).is_none());
    }
    assert!(decode_batch(body.clone(), &[(ID, 4), (ID, 5), (ID, 3)]).is_none());
    assert!(decode_batch(body, &entries[..2]).is_none());
}

#[tokio::test]
async fn client_checks_status_length_timeout_and_concurrency() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let app = Router::new()
        .route(
            "/_internal/image-pack/{id}",
            get(|headers: axum::http::HeaderMap| async move {
                assert_eq!(headers.get("x-isureal-blob-key").unwrap(), KEY);
                b"image".as_slice()
            }),
        )
        .route(
            "/_internal/image-pack/batch",
            post(|axum::Json(ids): axum::Json<Vec<String>>| async move {
                assert_eq!(ids, vec![ID]);
                let mut wire = 5u32.to_be_bytes().to_vec();
                wire.extend_from_slice(b"image");
                wire
            }),
        )
        .route(
            "/slow",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(1)).await;
                "late"
            }),
        )
        .route("/failed", get(|| async { StatusCode::SERVICE_UNAVAILABLE }));
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let client = Client::new(&origin, KEY, 50, Duration::from_millis(40), 1).unwrap();
    assert_eq!(client.read(ID, 5).await.unwrap(), b"image".as_slice());
    assert!(client.read(ID, 4).await.is_none());
    assert!(client.read(ID, 6).await.is_none());
    assert!(client.read("../secret", 5).await.is_none());
    assert_eq!(
        client.read_many(&[(ID, 5)]).await.unwrap()[0]
            .as_ref()
            .unwrap(),
        b"image".as_slice()
    );
    assert!(
        client
            .read_many(&[(ID, MAX_BYTES as u32 + 1)])
            .await
            .is_none()
    );
    assert!(
        client
            .request(Method::GET, "/failed", Bytes::new(), 100, client.timeout)
            .await
            .is_none()
    );
    assert!(
        client
            .request(Method::GET, "/slow", Bytes::new(), 100, client.timeout)
            .await
            .is_none()
    );
    let permit = client.permits.acquire().await.unwrap();
    assert!(
        client.read(ID, 5).await.is_none(),
        "permit wait is also bounded"
    );
    drop(permit);
    assert_eq!(client.read(ID, 5).await.unwrap(), b"image".as_slice());
    assert_eq!((0..100).filter(|&id| client.selected(id)).count(), 50);
    assert!(Client::new("http://user@localhost", KEY, 50, Duration::from_secs(1), 1).is_none());
    assert!(Client::new("http://localhost/path", KEY, 50, Duration::from_secs(1), 1).is_none());
    task.abort();
}

#[tokio::test]
#[ignore = "run alone: configures the process pack and remote client"]
async fn routed_pack_reads_match_local_with_batch_missing_and_remote_failure() {
    use crate::image_pack::{self, Index};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    };
    const SECOND: &str = "00000000-0000-4000-8000-000000000002";
    const UNKNOWN: &str = "00000000-0000-4000-8000-000000000003";
    let dir = std::env::temp_dir().join(format!("pack-remote-test-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("images.pack");
    std::fs::write(&path, b"firstsecond").unwrap();
    let index = Index::build(
        vec![
            (image_pack::canonical_uuid(ID).unwrap(), 0, 5),
            (image_pack::canonical_uuid(SECOND).unwrap(), 5, 6),
        ],
        11,
    )
    .unwrap();
    std::fs::write(image_pack::index_path(&path), index.encode()).unwrap();
    let available = Arc::new(AtomicBool::new(true));
    let singles = Arc::new(AtomicUsize::new(0));
    let batches = Arc::new(AtomicUsize::new(0));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let up = available.clone();
    let calls = singles.clone();
    let app = Router::new().route(
        "/_internal/image-pack/{id}",
        get(move || {
            let up = up.clone();
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                if up.load(Ordering::SeqCst) {
                    (StatusCode::OK, "first")
                } else {
                    (StatusCode::SERVICE_UNAVAILABLE, "unavailable")
                }
            }
        }),
    );
    let up = available.clone();
    let calls = batches.clone();
    let app = app.route(
        "/_internal/image-pack/batch",
        post(move |axum::Json(ids): axum::Json<Vec<String>>| {
            let up = up.clone();
            let calls = calls.clone();
            async move {
                calls.fetch_add(1, Ordering::SeqCst);
                assert!(ids.len() <= MAX_ITEMS);
                if !up.load(Ordering::SeqCst) {
                    return (StatusCode::SERVICE_UNAVAILABLE, Vec::new());
                }
                let mut out = Vec::new();
                for id in ids {
                    if id == ID {
                        out.extend_from_slice(&5u32.to_be_bytes());
                        out.extend_from_slice(b"first");
                    } else {
                        out.extend_from_slice(&u32::MAX.to_be_bytes());
                    }
                }
                (StatusCode::OK, out)
            }
        }),
    );
    let task = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    // SAFETY: this ignored test is invoked alone, before any configured reads.
    unsafe {
        std::env::set_var("ISUREAL_IMAGE_PACK", &path);
        std::env::set_var("ISUREAL_IMAGE_PACK_REMOTE", &origin);
        std::env::set_var("ISUREAL_IMAGE_PACK_REMOTE_PERCENT", "100");
        std::env::set_var("ISUREAL_BLOB_KEY", KEY);
    }
    let ids = [SECOND, ID, UNKNOWN, "bad/id", ID];
    let expected = image_pack::read_many_local(&ids).await;
    assert_eq!(
        image_pack::read_local(ID).await.unwrap(),
        b"first".as_slice()
    );
    assert_eq!(
        singles.load(Ordering::SeqCst),
        0,
        "the pack server must never route recursively"
    );
    assert_eq!(image_pack::read(ID).await.unwrap(), b"first".as_slice());
    assert_eq!(
        singles.load(Ordering::SeqCst),
        1,
        "configured read must reach remote"
    );
    assert_eq!(image_pack::read_many(&ids).await, expected);
    assert_eq!(
        batches.load(Ordering::SeqCst),
        1,
        "one export must use a batch, not per-image RPC"
    );
    let large_batch = vec![ID; MAX_ITEMS + 1];
    let large_result = image_pack::read_many(&large_batch).await;
    assert_eq!(large_result.len(), MAX_ITEMS + 1);
    assert!(
        large_result
            .iter()
            .all(|body| body.as_deref() == Some(b"first".as_slice()))
    );
    assert_eq!(
        batches.load(Ordering::SeqCst),
        3,
        "requests over 512 IDs must split"
    );
    assert!(image_pack::read(UNKNOWN).await.is_none());
    assert_eq!(
        singles.load(Ordering::SeqCst),
        1,
        "unknown IDs stay on the original path"
    );
    available.store(false, Ordering::SeqCst);
    assert_eq!(image_pack::read(ID).await.unwrap(), b"first".as_slice());
    assert_eq!(image_pack::read_many(&ids).await, expected);
    assert_eq!(singles.load(Ordering::SeqCst), 2);
    assert_eq!(batches.load(Ordering::SeqCst), 4);
    task.abort();
    std::fs::remove_dir_all(dir).unwrap();
}

// E1027（P2D）：遠隔の export の枠と単独の GET の振り分けは、設定・asia の日・両方の待ちの量で決まる
#[test]
fn spill_follows_the_settings_the_day_and_the_backlogs() {
    assert!(Spill::from_values(None, None, None).is_none());
    assert!(Spill::from_values(Some("0"), Some("0"), Some("1,1")).is_none());
    assert!(Spill::from_values(Some("x"), None, None).is_none());

    // export の枠だけ：1〜4 日目に 3 枠、5 日目以降は無し。単独の GET は回さない
    let exports = Spill::from_values(Some("3"), None, Some("1,1,1,1,0,0")).unwrap();
    assert_eq!(exports.export_permits(0).unwrap().available_permits(), 3);
    assert!(exports.export_permits(4).is_some());
    assert!(exports.export_permits(5).is_none());
    assert!(exports.export_permits(9).is_none());
    assert!(!exports.wants_single(3, usize::MAX, 0));

    // 単独の GET だけ：手元の待ちが閾値以上で、遠隔の待ちが手元より多くないとき
    let single = Spill::from_values(None, Some("1024"), None).unwrap();
    assert!(single.export_permits(1).is_none());
    assert!(!single.wants_single(3, 1024 * 1024 - 1, 0));
    assert!(single.wants_single(3, 1024 * 1024, 0));
    assert!(!single.wants_single(3, 2 << 20, (2 << 20) + 1));
    assert!(single.wants_single(3, 2 << 20, 2 << 20));
    // 日の指定が無ければ毎日
    assert!(single.wants_single(6, 2 << 20, 0));
}
