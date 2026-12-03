    use super::*;

    #[tokio::test]
    async fn capacity_hint_preserves_json_bytes_headers_and_growth() {
        for body in [
            serde_json::json!({"items": [], "hasMore": false}),
            serde_json::json!({"bio": "日本語\n\t\"\\\u{0000}".repeat(2000)}),
        ] {
            let mut expected = serde_json::to_vec(&body).unwrap();
            expected.push(b'\n');
            for capacity in [0, 128, 384, 64 * 1024] {
                let response = json_with_capacity(StatusCode::CREATED, &body, capacity).unwrap();
                assert_eq!(response.status(), StatusCode::CREATED);
                assert_eq!(response.headers()[header::CONTENT_TYPE], "application/json");
                let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
                    .await
                    .unwrap();
                assert_eq!(bytes.as_ref(), expected);
            }
        }
    }

    #[test]
    fn serialization_error_never_returns_a_partial_response() {
        struct Broken;
        impl Serialize for Broken {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                use serde::ser::SerializeSeq;
                let mut seq = serializer.serialize_seq(Some(2))?;
                seq.serialize_element("already written")?;
                Err(serde::ser::Error::custom("serialization failed"))
            }
        }
        assert!(json_with_capacity(StatusCode::OK, Broken, 384).is_err());
    }

    #[test]
    #[ignore = "manual release-mode JSON allocation comparison; no DB"]
    fn json_capacity_benchmark() {
        use std::hint::black_box;
        use std::time::Instant;

        let post = serde_json::json!({
            "id": "00000000-0000-4000-8000-000000000001",
            "author": {"id": "00000000-0000-4000-8000-000000000002", "username": "sample",
                "displayName": "テスト", "profileImageUrl": "x".repeat(180),
                "bio": "こんにちは", "accountType": "personal"},
            "postingWindowId": "00000000-0000-4000-8000-000000000003",
            "imageUrl": "x".repeat(180), "caption": "写真", "visibility": "friends",
            "location": {"kind": "none", "latitude": null, "longitude": null, "locality": null},
            "postedAt": "2026-11-09T00:00:00Z", "onTime": true, "lateSeconds": 0,
            "realmojis": [], "comments": []
        });
        let cases = [
            (
                "login",
                384,
                serde_json::json!({"token": "x".repeat(36), "user": {
                    "id": "x".repeat(36), "username": "sample", "displayName": "テスト",
                    "bio": "", "region": "asia", "accountType": "personal", "status": "active"
                }}),
            ),
            (
                "memory_day",
                128 + 1024,
                serde_json::json!({"items": [post.clone()], "hasMore": false}),
            ),
            (
                "memory_month",
                128 + 20 * 1024,
                serde_json::json!({"items": vec![post; 20], "hasMore": false}),
            ),
        ];
        for (name, capacity, body) in cases {
            let expected = serde_json::to_vec(&body).unwrap();
            let mut reserved = Vec::with_capacity(capacity);
            serde_json::to_writer(&mut reserved, &body).unwrap();
            assert_eq!(reserved, expected);
            let iterations = 10_000;
            for round in 0..4 {
                for hint in if round % 2 == 0 {
                    [128, capacity]
                } else {
                    [capacity, 128]
                } {
                    let start = Instant::now();
                    for _ in 0..iterations {
                        let mut data = Vec::with_capacity(hint);
                        serde_json::to_writer(&mut data, black_box(&body)).unwrap();
                        data.push(b'\n');
                        black_box(data);
                    }
                    eprintln!(
                        "{name} round={round} bytes={} hint={hint} ns={}",
                        expected.len() + 1,
                        start.elapsed().as_nanos() / iterations
                    );
                }
            }
        }
    }
