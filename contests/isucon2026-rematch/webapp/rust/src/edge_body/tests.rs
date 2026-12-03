    use super::*;

    const ID: &str = "01a1bf90-f3f5-758d-b7fc-776b93ee437e";

    #[test]
    fn mark_round_trips_only_with_token_and_canonical_id() {
        let image = Image { width: 640, height: 480 };
        let value = mark("tok", 10, &image, ID).unwrap();
        let text = value.to_str().unwrap();
        let parsed = parse_mark(text, "tok").unwrap();
        assert_eq!(parsed.image_id, ID);
        assert_eq!((parsed.image.width, parsed.image.height), (640, 480));
        assert!(parse_mark(text, "other").is_none());
        assert!(parse_mark("tok;10;640;480;not-a-uuid", "tok").is_none());
        assert!(parse_mark(&format!("tok;0;640;480;{ID}"), "tok").is_none());
        assert!(parse_mark(&format!("tok;10;640;480;{ID};x"), "tok").is_none());
    }

    #[tokio::test]
    async fn strip_image_empties_only_the_bound_image() {
        let boundary = "XyZ";
        let body = format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"caption\"\r\n\r\nhi\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"image\"\r\n\r\nnot-a-file\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"image\"; filename=\"a.jpg\"\r\nContent-Type: image/jpeg\r\n\r\nFIRST\r\n\
             --{boundary}\r\nContent-Disposition: form-data; name=\"visibility\"\r\n\r\npublic\r\n\
             --{boundary}--\r\n"
        );
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_str(&format!("multipart/form-data; boundary={boundary}")).unwrap(),
        );
        let stripped = strip_image(&headers, Bytes::from(body)).await.unwrap();
        let text = std::str::from_utf8(&stripped).unwrap();
        assert!(!text.contains("FIRST"));
        assert!(text.contains("not-a-file") && text.contains("public") && text.contains("hi"));
        // asia1 の Bind と同じ解析で、画像は空・他の値はそのまま
        let mut multipart = multer::Multipart::new(
            futures_util::stream::once(async move { Ok::<_, std::convert::Infallible>(stripped) }),
            boundary,
        );
        let mut seen = Vec::new();
        while let Some(field) = multipart.next_field().await.unwrap() {
            let name = field.name().unwrap().to_owned();
            let file = field.file_name().map(str::to_owned);
            seen.push((name, file, field.bytes().await.unwrap()));
        }
        assert_eq!(seen.len(), 4);
        assert_eq!(seen[2].1.as_deref(), Some("a.jpg"));
        assert!(seen[2].2.is_empty());
        assert_eq!(&seen[3].2[..], b"public");
    }

    const KEY: &str = "edge-body-test-key-0123456789abcdef";

    #[test]
    #[ignore = "run alone: initializes the process-wide EB trust setting"]
    fn gc_nonce_requires_a_trusted_durable_body_mark() {
        // SAFETY: explicitly isolated test, before accessing TRUST.
        unsafe { std::env::set_var("ISUREAL_EDGE_BODY_TRUST", "1"); }
        let id = uuid::Uuid::new_v4().to_string();
        let nonce = uuid::Uuid::new_v4().to_string();
        let mut headers = HeaderMap::new();
        headers.insert(GC_HEADER, HeaderValue::from_str(&nonce).unwrap());
        assert!(trusted(&headers, Some(KEY), 0).is_none());
        headers.insert(BODY_HEADER, mark("wrong-key", 12, &Image { width: 1, height: 1 }, &id).unwrap());
        assert!(trusted(&headers, Some(KEY), 0).unwrap().is_none());
        headers.insert(BODY_HEADER, mark(KEY, 12, &Image { width: 1, height: 1 }, &id).unwrap());
        assert_eq!(trusted(&headers, Some(KEY), 0).unwrap().unwrap().gc_nonce.as_deref(), Some(nonce.as_str()));
        assert!(trusted(&headers, Some(KEY), 12).is_none(), "ordinary body never uses a GC proof");
        headers.insert(GC_HEADER, HeaderValue::from_static("invalid"));
        assert!(trusted(&headers, Some(KEY), 0).unwrap().unwrap().gc_nonce.is_none());
    }

    fn test_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("edge-body-{name}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// asia2 の blob の PUT・GET だけを真似る（受けた本体を覚える）
    async fn fake_blob() -> (String, Arc<std::sync::Mutex<std::collections::HashMap<String, Bytes>>>) {
        let seen = Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = seen.clone();
        let app = axum::Router::new().route(
            "/_internal/blobs/{id}",
            axum::routing::put(move |UrlPath(id): UrlPath<String>, body: Bytes| {
                let state = state.clone();
                async move {
                    state.lock().unwrap().insert(id, body);
                    StatusCode::CREATED
                }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://{addr}"), seen)
    }

    // SAFETY: 試験のプロセスで鍵を1つの値に決めるだけ（他の試験はこの変数を読まない）
    fn set_key() {
        unsafe { std::env::set_var("ISUREAL_BLOB_KEY", KEY) };
    }

    // 受け口：同期して書いた本体は鍵付きの GET で返し、201 の後の後送が済んだら手元から消える
    #[tokio::test]
    async fn store_serves_until_shipped_then_removes() {
        set_key();
        let (origin, seen) = fake_blob().await;
        let directory = test_dir("ship");
        let store = Arc::new(Store {
            directory: directory.clone(),
            ship: RemoteBlob::new(&origin, true).unwrap(),
            permits: tokio::sync::Semaphore::new(2),
        });
        store.put(ID, Bytes::from_static(b"JPEG")).await.unwrap();
        let mut headers = HeaderMap::new();
        assert_eq!(store.serve(ID, &headers).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(store.head(ID, &headers).await, StatusCode::NOT_FOUND);
        headers.insert("x-isureal-blob-key", HeaderValue::from_static(KEY));
        assert_eq!(store.serve(ID, &headers).await.status(), StatusCode::OK);
        assert_eq!(store.head(ID, &headers).await, StatusCode::OK);
        assert_eq!(store.head("../invalid", &headers).await, StatusCode::NOT_FOUND);
        store.ship(ID.to_owned());
        for _ in 0..100 {
            if !directory.join(ID).exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!directory.join(ID).exists());
        assert_eq!(&seen.lock().unwrap()[ID][..], b"JPEG");
        assert_eq!(store.serve(ID, &headers).await.status(), StatusCode::NOT_FOUND);
        assert_eq!(store.head(ID, &headers).await, StatusCode::NOT_FOUND);
        let _ = std::fs::remove_dir_all(directory);
    }

    // 再起動：書きかけ（.upload-*.tmp）は消し、残った本体は後送し直す対象にする
    #[test]
    fn pending_lists_bodies_and_removes_partial_writes() {
        let directory = test_dir("pending");
        std::fs::write(directory.join(ID), b"x").unwrap();
        let partial = directory.join(format!(".upload-{}.tmp", uuid::Uuid::new_v4()));
        std::fs::write(&partial, b"y").unwrap();
        std::fs::write(directory.join("not-an-id"), b"z").unwrap();
        assert_eq!(pending(&directory), vec![ID.to_owned()]);
        assert!(!partial.exists());
        let _ = std::fs::remove_dir_all(directory);
    }

    #[tokio::test]
    async fn strip_image_refuses_unsafe_names() {
        let body = "--b\r\nContent-Disposition: form-data; name=\"image\"; filename=\"a\\\"b.jpg\"\r\n\r\nX\r\n--b--\r\n";
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("multipart/form-data; boundary=b"),
        );
        assert!(strip_image(&headers, Bytes::from(body)).await.is_none());
    }
