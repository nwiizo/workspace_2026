    use super::read_profile_image;
    use crate::request_drain::RejectedTail;
    use std::io;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::Poll;

    use crate::api_error::AbuseEvent;
    use crate::config::Config;
    use crate::context::HandlerContext;
    use crate::ip_ban::IpBanList;
    use crate::profile_image_api::put_profile_image_handler;
    use crate::session::Session;
    use axum::Extension;
    use axum::body::{Body, to_bytes};
    use axum::extract::State;
    use axum::http::{Request, StatusCode, header};
    use axum::response::{IntoResponse, Response};
    use bytes::Bytes;
    use chrono::Utc;
    use futures_util::{StreamExt, poll, stream};
    use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
    use tokio::sync::Notify;

    fn context() -> Arc<HandlerContext> {
        let db = PgPoolOptions::new().max_connections(1).connect_lazy_with(
            PgConnectOptions::new()
                .host("127.0.0.1")
                .port(9)
                .username("j2_test_only")
                .password("unused_test_only")
                .database("j2_test_only"),
        );
        let (_, window_version) = tokio::sync::watch::channel(0);
        Arc::new(HandlerContext {
            db,
            config: Config {
                region: "asia".into(),
                db_host: "127.0.0.1".into(),
                db_port: "9".into(),
                db_user: "j2_test_only".into(),
                db_password: "unused_test_only".into(),
                db_name: "j2_test_only".into(),
                log_level: "info".into(),
            },
            ip_bans: IpBanList::default(),
            window_version,
        })
    }

    fn session() -> Session {
        Session {
            region: "asia".into(),
            token: "test_only".into(),
            user_id: "test_only".into(),
            token_hash: "test_only".into(),
            created_at: Utc::now(),
        }
    }

    fn request(body: Body) -> Request<Body> {
        Request::builder()
            .method("PUT")
            .uri("/api/me/profile-image")
            .header(header::CONTENT_TYPE, "image/jpeg")
            .body(body)
            .unwrap()
    }

    async fn assert_invalid_image(response: Response) {
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            response.extensions().get::<AbuseEvent>().unwrap().0,
            "invalid_image"
        );
        let data = to_bytes(response.into_body(), 4096).await.unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&data).unwrap(),
            serde_json::json!({"error": "invalid_profile_image"}),
        );
    }

    #[tokio::test]
    async fn content_type_error_does_not_poll_body() {
        let polls = Arc::new(AtomicUsize::new(0));
        let observed = polls.clone();
        let data = stream::poll_fn(move |_| {
            observed.fetch_add(1, Ordering::SeqCst);
            Poll::Ready(None::<Result<Bytes, io::Error>>)
        });
        let mut req = request(Body::from_stream(data));
        req.headers_mut()
            .insert(header::CONTENT_TYPE, "image/png".parse().unwrap());
        let response = put_profile_image_handler(State(context()), Extension(session()), req)
            .await
            .unwrap_err()
            .into_response();
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert!(response.extensions().get::<AbuseEvent>().is_none());
        assert_eq!(polls.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn finite_invalid_image_keeps_abuse_event() {
        let response = put_profile_image_handler(
            State(context()),
            Extension(session()),
            request(Body::from("not a JPEG")),
        )
        .await
        .unwrap_err()
        .into_response();
        assert_invalid_image(response).await;
    }

    #[tokio::test]
    async fn body_io_error_keeps_internal_error() {
        let data =
            stream::once(async { Err::<Bytes, _>(io::Error::other("synthetic_read_failure")) });
        let result = put_profile_image_handler(
            State(context()),
            Extension(session()),
            request(Body::from_stream(data)),
        )
        .await
        .unwrap_err();
        assert!(result.to_string().contains("failed to read request body"));
        let response = result.into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(response.extensions().get::<AbuseEvent>().is_none());
    }

    #[tokio::test]
    async fn rejects_bad_prefix_before_reading_tail() {
        let gate = Arc::new(Notify::new());
        let tail_waiting = Arc::new(AtomicBool::new(false));
        let tail_gate = gate.clone();
        let tail_observed = tail_waiting.clone();
        let prefix = stream::once(async { Ok::<_, io::Error>(Bytes::from_static(&[0, 0])) });
        let tail = stream::once(async move {
            tail_observed.store(true, Ordering::SeqCst);
            tail_gate.notified().await;
            Ok::<_, io::Error>(Bytes::new())
        });
        let mut req = request(Body::from_stream(prefix.chain(tail)));
        req.headers_mut()
            .insert(header::CONTENT_LENGTH, "20971520".parse().unwrap());
        let handler = put_profile_image_handler(State(context()), Extension(session()), req);
        tokio::pin!(handler);

        // Poll the real handler while the tail is explicitly held Pending. If it
        // waits, release the gate and verify its eventual response before failing.
        // A timeout, scheduler delay, or an unpolled stream cannot create the RED.
        let (before_tail, result) = match poll!(handler.as_mut()) {
            Poll::Ready(result) => (true, result),
            Poll::Pending => {
                assert!(
                    tail_waiting.load(Ordering::SeqCst),
                    "must actually reach the gated tail"
                );
                gate.notify_one();
                (false, handler.await)
            }
        };
        assert_invalid_image(result.unwrap_err().into_response()).await;
        assert!(
            before_tail,
            "400 was delayed until the gated body tail was released"
        );
    }

    #[tokio::test]
    async fn rejected_tail_is_drained_after_early_response() {
        // 400を返した後も残りを最後まで読み、hyperが未読データ付きで閉じない（RST→nginx 502）ようにする。
        let finished = Arc::new(Notify::new());
        let observed = finished.clone();
        let prefix = stream::once(async { Ok::<_, io::Error>(Bytes::from_static(&[0, 0])) });
        let tail =
            stream::iter((0..4).map(|_| Ok::<_, io::Error>(Bytes::from(vec![0x55; 1 << 20]))))
                .chain(stream::once(async move {
                    observed.notify_one();
                    Ok::<_, io::Error>(Bytes::new())
                }));
        let result = read_profile_image(Body::from_stream(prefix.chain(tail)), RejectedTail::Drain).await;
        assert_invalid_image(result.unwrap_err().into_response()).await;
        tokio::time::timeout(std::time::Duration::from_secs(5), finished.notified())
            .await
            .expect("rejected tail must be read to the end in the background");
    }

    #[tokio::test]
    async fn split_prefix_and_compatibility_bytes_are_preserved() {
        let tiny = include_bytes!("../state/tiny.jpg").to_vec();
        let mut extra = tiny.clone();
        extra.splice(2..2, [0x12, 0x00, 0x34]);
        let mut large = tiny.clone();
        large.resize(4 * 1024 * 1024 + 1, 0);
        for input in [tiny, extra, large] {
            let chunks = vec![
                Bytes::new(),
                Bytes::copy_from_slice(&input[..1]),
                Bytes::new(),
                Bytes::copy_from_slice(&input[1..2]),
                Bytes::copy_from_slice(&input[2..]),
            ];
            let body = Body::from_stream(stream::iter(chunks.into_iter().map(Ok::<_, io::Error>)));
            let actual = read_profile_image(body, RejectedTail::Drain).await.unwrap();
            assert_eq!(actual.as_ref(), input);
            let image = crate::jpeg::decode(actual).await.unwrap();
            assert_eq!((image.width, image.height), (8, 8));
        }
    }

    #[tokio::test]
    async fn accepted_single_chunk_keeps_its_allocation() {
        // A copy into BytesMut would pass byte-equality checks but increase
        // peak memory for every admitted upload. The old collector shares this.
        let mut input = include_bytes!("../state/tiny.jpg").to_vec();
        input.resize(4 * 1024 * 1024 + 1, 0);
        let input = Bytes::from(input);
        let address = input.as_ptr();
        let output = read_profile_image(Body::from(input.clone()), RejectedTail::Drain).await.unwrap();
        assert_eq!(output, input);
        assert_eq!(output.as_ptr(), address);
    }

    #[tokio::test]
    async fn empty_short_and_split_invalid_prefix_keep_abuse() {
        for input in [vec![], vec![0xff], vec![0xff, 0], vec![0], vec![0xff, 0xd8]] {
            let chunks = input
                .into_iter()
                .map(|b| Ok::<_, io::Error>(Bytes::from(vec![b])));
            let result = put_profile_image_handler(
                State(context()),
                Extension(session()),
                request(Body::from_stream(stream::iter(chunks))),
            )
            .await
            .unwrap_err();
            assert_invalid_image(result.into_response()).await;
        }
    }

    #[tokio::test]
    async fn matching_prefix_does_not_hide_body_io_error() {
        let chunks = vec![
            Ok(Bytes::from_static(&[0xff])),
            Ok(Bytes::from_static(&[0xd8])),
            Err(io::Error::other("synthetic_tail_failure")),
        ];
        let error = read_profile_image(Body::from_stream(stream::iter(chunks)), RejectedTail::Drain)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("failed to read request body"));
        assert!(error.to_string().contains("synthetic_tail_failure"));
        let response = error.into_response();
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert!(response.extensions().get::<AbuseEvent>().is_none());
    }

    #[tokio::test]
    async fn early_rejection_keeps_guard_action_log() {
        use crate::action_log::{ActionLog, action_log_middleware};
        use axum::{Router, middleware, routing::put};
        use std::sync::Mutex;
        use tower::ServiceExt;

        #[derive(Clone)]
        struct Capture(Arc<Mutex<Vec<u8>>>);
        impl io::Write for Capture {
            fn write(&mut self, data: &[u8]) -> io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(data);
                Ok(data.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let captured = Capture(Arc::new(Mutex::new(Vec::new())));
        let app = Router::new()
            .route("/api/me/profile-image", put(put_profile_image_handler))
            // Authentication is an external boundary here. Mirror its Session
            // attachment while exercising the real action logger and handler.
            .layer(middleware::from_fn(
                |mut req: Request<Body>, next: middleware::Next| async move {
                    req.extensions_mut().insert(session());
                    let mut response = next.run(req).await;
                    response.extensions_mut().insert(session());
                    response
                },
            ))
            .layer(middleware::from_fn_with_state(
                ActionLog::new("info", captured.clone()),
                action_log_middleware,
            ))
            .with_state(context());
        let prefix = stream::once(async { Ok::<_, io::Error>(Bytes::from_static(b"xx")) });
        let body = Body::from_stream(prefix.chain(stream::pending()));
        let mut req = request(body);
        req.headers_mut()
            .insert("X-Client-IP", "192.0.2.1".parse().unwrap());
        let response = app.oneshot(req).await.unwrap();
        assert_invalid_image(response).await;
        let log: serde_json::Value = serde_json::from_slice(&captured.0.lock().unwrap()).unwrap();
        assert_eq!(log["action"], "put_profile_image");
        assert_eq!(log["status"], 400);
        assert_eq!(log["abuse"], "invalid_image");
        assert_eq!(log["ip"], "192.0.2.1");
        assert_eq!(log["user_id"], "test_only");
    }

    #[tokio::test]
    async fn unauthenticated_request_responds_without_waiting_and_drains_body() {
        use axum::{Router, middleware, routing::put};
        use tower::ServiceExt;
        let polls = Arc::new(AtomicUsize::new(0));
        let observed = polls.clone();
        let polled = Arc::new(Notify::new());
        let signal = polled.clone();
        let app = Router::new()
            .route("/api/me/profile-image", put(put_profile_image_handler))
            .layer(middleware::from_fn_with_state(
                (context(), true),
                crate::session::session_middleware,
            ))
            .with_state(context());
        // 本文は永久にPending。401はこれを待たずに返り、本文は背景で読みに行く（RST→502を避ける）。
        let data = stream::poll_fn(move |_| {
            observed.fetch_add(1, Ordering::SeqCst);
            signal.notify_one();
            Poll::Pending::<Option<Result<Bytes, io::Error>>>
        });
        let response = app.oneshot(request(Body::from_stream(data))).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(response.extensions().get::<AbuseEvent>().is_none());
        tokio::time::timeout(std::time::Duration::from_secs(5), polled.notified())
            .await
            .expect("401 profile body must be drained in the background");
        assert!(polls.load(Ordering::SeqCst) >= 1);
    }

    #[tokio::test]
    async fn preauth_drain_covers_every_body_method_but_not_get() {
        // E308：本文を持つ POST・PUT・PATCH は経路を問わず読み捨て、GET・DELETE は触らない
        let drained = Arc::new(AtomicUsize::new(0));
        for (method, uri) in [
            ("POST", "/api/me/profile-image"),
            ("PUT", "/api/posts"),
            ("POST", "/api/posts/x/realmojis"),
            ("PATCH", "/api/me"),
        ] {
            let observed = drained.clone();
            let data = stream::poll_fn(move |_| {
                observed.fetch_add(1, Ordering::SeqCst);
                Poll::Ready(None::<Result<Bytes, io::Error>>)
            });
            let req = Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::from_stream(data))
                .unwrap();
            crate::request_drain::drain_rejected_request(req);
        }
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(drained.load(Ordering::SeqCst), 4);
        let polls = Arc::new(AtomicUsize::new(0));
        for (method, uri) in [("GET", "/api/me"), ("DELETE", "/api/me/profile-image")] {
            let observed = polls.clone();
            let data = stream::poll_fn(move |_| {
                observed.fetch_add(1, Ordering::SeqCst);
                Poll::Ready(None::<Result<Bytes, io::Error>>)
            });
            let req = Request::builder()
                .method(method)
                .uri(uri)
                .body(Body::from_stream(data))
                .unwrap();
            crate::request_drain::drain_rejected_request(req);
        }
        tokio::task::yield_now().await;
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(polls.load(Ordering::SeqCst), 0);
    }

    // Real TCP/Hyper boundary: do not complete the request body before reading
    // the entire error JSON. A missing response, RST or truncated body fails.
    async fn assert_http_early_errors(address: std::net::SocketAddr) {
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;
        for (framing, content_type, prefix, expected_status, expected_body) in [
            (
                "Content-Length: 20971520",
                "image/jpeg",
                "xx",
                "400",
                "invalid_profile_image",
            ),
            (
                "Transfer-Encoding: chunked",
                "image/jpeg",
                "2\r\nxx\r\n",
                "400",
                "invalid_profile_image",
            ),
            (
                "Content-Length: 20971520",
                "image/png",
                "",
                "415",
                "unsupported_media_type",
            ),
        ] {
            let mut socket = TcpStream::connect(address).await.unwrap();
            socket.write_all(format!(
                "PUT /api/me/profile-image HTTP/1.1\r\nHost: localhost\r\nContent-Type: {content_type}\r\n{framing}\r\n\r\n{prefix}"
            ).as_bytes()).await.unwrap();
            let result = tokio::time::timeout(Duration::from_secs(2), async {
                let mut headers = Vec::new();
                while !headers.ends_with(b"\r\n\r\n") {
                    assert!(headers.len() < 4096);
                    headers.push(socket.read_u8().await.unwrap());
                }
                let headers = String::from_utf8(headers).unwrap();
                assert!(
                    headers.starts_with(&format!("HTTP/1.1 {expected_status} ")),
                    "{headers}"
                );
                let length: usize = headers
                    .lines()
                    .find_map(|line| {
                        line.to_ascii_lowercase()
                            .strip_prefix("content-length: ")
                            .map(str::to_owned)
                    })
                    .unwrap()
                    .parse()
                    .unwrap();
                let mut body = vec![0; length];
                socket.read_exact(&mut body).await.unwrap();
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                    serde_json::json!({"error": expected_body})
                );
            })
            .await;
            assert!(
                result.is_ok(),
                "response waited for untransmitted request tail: {framing}"
            );
        }
    }

    async fn assert_in_flight_upload_keeps_error_json(address: std::net::SocketAddr) {
        use std::time::Duration;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;
        let socket = TcpStream::connect(address).await.unwrap();
        let (mut reader, mut writer) = socket.into_split();
        writer.write_all(b"PUT /api/me/profile-image HTTP/1.1\r\nHost: localhost\r\nContent-Type: image/jpeg\r\nContent-Length: 20971520\r\n\r\nxx").await.unwrap();
        let sender = tokio::spawn(async move {
            let tail = vec![0; 1024 * 1024];
            // The response may legitimately stop this upload. The read side
            // must still get the whole 400, not RST/truncated JSON/502.
            writer.write_all(&tail).await
        });
        tokio::time::timeout(Duration::from_secs(2), async {
            let mut headers = Vec::new();
            while !headers.ends_with(b"\r\n\r\n") {
                assert!(headers.len() < 4096);
                headers.push(reader.read_u8().await.unwrap());
            }
            let headers = String::from_utf8(headers).unwrap();
            assert!(headers.starts_with("HTTP/1.1 400 "), "{headers}");
            let length: usize = headers
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length: ")
                        .map(str::to_owned)
                })
                .unwrap()
                .parse()
                .unwrap();
            let mut body = vec![0; length];
            reader.read_exact(&mut body).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                serde_json::json!({"error": "invalid_profile_image"})
            );
        })
        .await
        .expect("in-flight upload hid the response");
        sender.abort();
        let _ = sender.await;
    }

    async fn read_http_response(socket: &mut tokio::net::TcpStream) -> (u16, Vec<u8>) {
        use tokio::io::AsyncReadExt;
        let mut headers = Vec::new();
        while !headers.ends_with(b"\r\n\r\n") {
            assert!(headers.len() < 4096);
            headers.push(socket.read_u8().await.unwrap());
        }
        let headers = String::from_utf8(headers).unwrap();
        let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
        let length: usize = headers
            .lines()
            .find_map(|line| {
                line.to_ascii_lowercase()
                    .strip_prefix("content-length: ")
                    .map(str::to_owned)
            })
            .unwrap()
            .parse()
            .unwrap();
        assert!(length < 4096, "unexpected response size: {headers}");
        let mut body = vec![0; length];
        socket.read_exact(&mut body).await.unwrap();
        (status, body)
    }

    async fn assert_small_errors_preserve_keep_alive(address: std::net::SocketAddr) {
        use tokio::{
            io::AsyncWriteExt,
            net::TcpStream,
            time::{Duration, timeout},
        };
        let mut socket = TcpStream::connect(address).await.unwrap();
        // Two complete requests in the same write also catch framing bleed:
        // the second request must not be interpreted as the first body's tail.
        socket.write_all(b"PUT /api/me/profile-image HTTP/1.1\r\nHost: localhost\r\nContent-Type: image/jpeg\r\nContent-Length: 2\r\n\r\nxxPUT /api/me/profile-image HTTP/1.1\r\nHost: localhost\r\nContent-Type: image/png\r\nContent-Length: 0\r\n\r\n").await.unwrap();
        for (status, code) in [
            (400, "invalid_profile_image"),
            (415, "unsupported_media_type"),
        ] {
            let (actual, body) = timeout(Duration::from_secs(2), read_http_response(&mut socket))
                .await
                .unwrap();
            assert_eq!(actual, status);
            assert_eq!(
                serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                serde_json::json!({"error": code})
            );
        }
    }

    async fn assert_nginx_declared_size_boundary(address: std::net::SocketAddr) {
        use tokio::{
            io::AsyncWriteExt,
            net::TcpStream,
            time::{Duration, timeout},
        };
        for (length, status, prefix) in [
            (32 * 1024 * 1024, 400, "xx"),
            (32 * 1024 * 1024 + 1, 413, ""),
        ] {
            let mut socket = TcpStream::connect(address).await.unwrap();
            socket.write_all(format!("PUT /api/me/profile-image HTTP/1.1\r\nHost: localhost\r\nContent-Type: image/jpeg\r\nContent-Length: {length}\r\n\r\n{prefix}").as_bytes()).await.unwrap();
            let (actual, body) = timeout(Duration::from_secs(2), read_http_response(&mut socket))
                .await
                .unwrap();
            assert_eq!(actual, status);
            if status == 400 {
                assert_eq!(
                    serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
                    serde_json::json!({"error": "invalid_profile_image"})
                );
            } else {
                assert!(!body.is_empty());
            }
        }
    }

    async fn assert_buffered_profile_waits_for_tail(address: std::net::SocketAddr) {
        use tokio::{
            io::AsyncWriteExt,
            net::TcpStream,
            time::{Duration, timeout},
        };
        let mut socket = TcpStream::connect(address).await.unwrap();
        // Establish a working connection before withholding the next body.
        socket.write_all(b"PUT /api/me/profile-image HTTP/1.1\r\nHost: localhost\r\nContent-Type: image/png\r\nContent-Length: 0\r\n\r\n").await.unwrap();
        assert_eq!(read_http_response(&mut socket).await.0, 415);
        let length = 2 * 1024 * 1024;
        socket.write_all(format!("PUT /api/me/profile-image HTTP/1.1\r\nHost: localhost\r\nContent-Type: image/jpeg\r\nContent-Length: {length}\r\n\r\nxx").as_bytes()).await.unwrap();
        assert!(
            timeout(Duration::from_millis(100), read_http_response(&mut socket))
                .await
                .is_err(),
            "buffered baseline unexpectedly responded before its body tail"
        );
        socket.write_all(&vec![0; length - 2]).await.unwrap();
        let (status, body) = timeout(Duration::from_secs(2), read_http_response(&mut socket))
            .await
            .unwrap();
        assert_eq!(status, 400);
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
            serde_json::json!({"error": "invalid_profile_image"})
        );
    }

    // Reproduce the old full-collection point without editing production code.
    // This fixture tests transport only; it does not model admission scheduling.
    async fn buffered_profile_fixture(
        h: State<Arc<HandlerContext>>,
        session: Extension<Session>,
        mut req: Request<Body>,
    ) -> Result<Response, crate::api_error::Error> {
        use anyhow::Context as _;
        if req
            .headers()
            .get(header::CONTENT_TYPE)
            .map(|v| v.as_bytes())
            == Some(b"image/jpeg")
        {
            let (parts, body) = req.into_parts();
            let data = to_bytes(body, usize::MAX)
                .await
                .context("failed to read request body")?;
            req = Request::from_parts(parts, Body::from(data));
        }
        put_profile_image_handler(h, session, req).await
    }

    // Run only in the assigned isolated nginx environment (hdymac), never on
    // contest hosts. Uses actual repository locations with private ports/paths.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires native nginx; run via main on isolated hdymac"]
    async fn nginx_early_errors_have_complete_framing() {
        run_nginx_boundary_suite(false).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "requires native nginx; transport baseline for the streaming candidate"]
    async fn nginx_buffered_baseline_waits_for_complete_body() {
        run_nginx_boundary_suite(true).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "Linux RSS probe with eight 32MiB bodies; run only via main on hdymac"]
    #[allow(clippy::assertions_on_constants)] // 明示実行時のLinux前提を検査する。
    async fn profile_admission_maximum_body_probe() {
        use axum::{Router, middleware, routing::put};
        use std::time::Duration;
        use tower::ServiceExt;
        assert!(
            cfg!(target_os = "linux"),
            "RSS probe requires isolated Linux"
        );
        let memory = || {
            std::fs::read_to_string("/proc/self/status")
                .unwrap()
                .lines()
                .filter(|line| line.starts_with("VmRSS:") || line.starts_with("VmHWM:"))
                .map(str::to_owned)
                .collect::<Vec<_>>()
                .join(" ")
        };
        eprintln!("profile maximum body before: {}", memory());
        let app = Router::new()
            .route("/api/me/profile-image", put(put_profile_image_handler))
            .layer(Extension(session()))
            .layer(middleware::from_fn(crate::admission::profile_image))
            .with_state(context());
        let (release, gate) = tokio::sync::watch::channel(false);
        let waiting = Arc::new(AtomicUsize::new(0));
        let reached = Arc::new(Notify::new());
        let mut requests = Vec::new();
        for _ in 0..8 {
            // Each request owns an independent allocation. Sharing Bytes across
            // these requests would understate the memory of eight uploads.
            // Nonzero fill commits the pages; a lazy zero allocation would
            // understate RSS compared with bytes received from real sockets.
            let mut data = vec![0x55; 32 * 1024 * 1024 - 1];
            data[..4].copy_from_slice(&[0xff, 0xd8, 0xff, 0xd9]);
            let first = stream::once(async move { Ok::<_, io::Error>(Bytes::from(data)) });
            let mut gate = gate.clone();
            let waiting = waiting.clone();
            let reached = reached.clone();
            let tail = stream::once(async move {
                waiting.fetch_add(1, Ordering::SeqCst);
                reached.notify_one();
                gate.wait_for(|release| *release).await.unwrap();
                Ok::<_, io::Error>(Bytes::from_static(&[0]))
            });
            let mut req = request(Body::from_stream(first.chain(tail)));
            req.headers_mut()
                .insert(header::CONTENT_LENGTH, "33554432".parse().unwrap());
            requests.push(tokio::spawn(app.clone().oneshot(req)));
        }
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let notified = reached.notified();
                if waiting.load(Ordering::SeqCst) == 8 {
                    break;
                }
                notified.await;
            }
        })
        .await
        .expect("eight admitted uploads did not reach their withheld tail");
        eprintln!("profile maximum body eight retained: {}", memory());
        let mut ninth_request = request(Body::empty());
        ninth_request
            .headers_mut()
            .insert(header::CONTENT_TYPE, "image/png".parse().unwrap());
        let ninth = app.oneshot(ninth_request);
        tokio::pin!(ninth);
        assert!(
            poll!(ninth.as_mut()).is_pending(),
            "ninth request bypassed admission"
        );
        release.send(true).unwrap();
        for request in requests {
            let response = tokio::time::timeout(Duration::from_secs(10), request)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_invalid_image(response).await;
        }
        assert_eq!(
            ninth.await.unwrap().status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );
        eprintln!("profile maximum body after: {}", memory());
    }

    async fn run_nginx_boundary_suite(buffered: bool) {
        use axum::{Router, routing::put};
        use std::{
            fs,
            net::TcpListener as StdListener,
            process::{Child, Command},
            time::Duration,
        };
        use tokio::net::{TcpListener, TcpStream};

        struct Nginx(Child);
        impl Drop for Nginx {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let method = if buffered {
            put(buffered_profile_fixture)
        } else {
            put(put_profile_image_handler)
        };
        let app = Router::new()
            .route("/api/me/profile-image", method)
            .layer(Extension(session()))
            .layer(axum::middleware::from_fn(crate::admission::profile_image))
            .with_state(context());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let app_address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let reservation = StdListener::bind("127.0.0.1:0").unwrap();
        let inner_address = reservation.local_addr().unwrap();
        let outer_reservation = StdListener::bind("127.0.0.1:0").unwrap();
        let outer_address = outer_reservation.local_addr().unwrap();
        let asia2_reservation = StdListener::bind("127.0.0.1:0").unwrap();
        let asia2_address = asia2_reservation.local_addr().unwrap();
        let america_reservation = StdListener::bind("127.0.0.1:0").unwrap();
        let america_address = america_reservation.local_addr().unwrap();
        let root = std::env::temp_dir().join(format!(
            "isureal-stream-buffered-{buffered}-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir(&root).unwrap();
        let binary = std::env::var_os("NGINX_BIN").unwrap_or_else(|| "nginx".into());
        let inner_site =
            include_str!("../../../../hosts/isucon1/etc/nginx/sites-available/isureal.conf")
                .replace("listen 80", &format!("listen {inner_address}"))
                .replace("127.0.0.1:8080", &app_address.to_string())
                .replace("127.0.0.1:8081", &app_address.to_string())
                .replace("127.0.0.1:8082", &app_address.to_string());
        let outer_site =
            include_str!("../../../../hosts/isucon2/etc/nginx/sites-available/isureal.conf")
                .replace("listen 80", &format!("listen {outer_address}"))
                .replace("192.168.1.10:80", &inner_address.to_string());
        let asia2_site =
            include_str!("../../../../hosts/isucon4/etc/nginx/sites-available/isureal.conf")
                .replace("listen 80", &format!("listen {asia2_address}"))
                .replace("127.0.0.1:8080", &app_address.to_string())
                .replace("127.0.0.1:8081", &app_address.to_string())
                .replace("127.0.0.1:8082", &app_address.to_string());
        let america_site =
            include_str!("../../../../hosts/isucon3/etc/nginx/sites-available/isureal.conf")
                .replace("listen 80", &format!("listen {america_address}"))
                .replace("192.168.1.10:80", &inner_address.to_string());
        let mut proxies = Vec::new();
        drop(reservation);
        drop(outer_reservation);
        drop(asia2_reservation);
        drop(america_reservation);
        for (name, site, address) in [
            ("inner", inner_site, inner_address),
            ("outer", outer_site, outer_address),
            ("asia2", asia2_site, asia2_address),
            ("america", america_site, america_address),
        ] {
            let site = if buffered {
                site.replace(
                    "proxy_request_buffering off;",
                    "proxy_request_buffering on;",
                )
            } else {
                site
            };
            let prefix = root.join(name);
            fs::create_dir(&prefix).unwrap();
            fs::create_dir(prefix.join("body")).unwrap();
            fs::write(prefix.join("site.conf"), site).unwrap();
            let config = format!(
                "daemon off; master_process off; worker_processes 1; thread_pool image_io threads=2 max_queue=128; pid {0}/nginx.pid; error_log {0}/error.log info;\n\
                 events {{ worker_connections 128; }}\n\
                 http {{ sendfile on; tcp_nopush on; client_body_buffer_size 1m; client_body_temp_path {0}/body;\n\
                 log_format transfer '$status $request_length $http_content_length $upstream_status';\n\
                 access_log {0}/access.log transfer; include {0}/site.conf; }}",
                prefix.display()
            );
            let config_path = prefix.join("nginx.conf");
            fs::write(&config_path, config).unwrap();
            assert!(
                Command::new(&binary)
                    .arg("-t")
                    .arg("-p")
                    .arg(&prefix)
                    .arg("-c")
                    .arg(&config_path)
                    .status()
                    .unwrap()
                    .success()
            );
            proxies.push(Nginx(
                Command::new(&binary)
                    .arg("-p")
                    .arg(&prefix)
                    .arg("-c")
                    .arg(&config_path)
                    .spawn()
                    .unwrap(),
            ));
            tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if TcpStream::connect(address).await.is_ok() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
        }
        eprintln!("nginx streaming evidence: {}", root.display());
        let addresses = [inner_address, outer_address, asia2_address, america_address];
        if buffered {
            for address in addresses {
                assert_buffered_profile_waits_for_tail(address).await;
            }
        } else {
            for address in addresses {
                assert_small_errors_preserve_keep_alive(address).await;
                assert_nginx_declared_size_boundary(address).await;
            }
            // Repeat to detect intermittent response truncation/502 as the peer
            // closes with an unread large body. No credentials or DB are accessed.
            for _ in 0..8 {
                for address in addresses {
                    assert_http_early_errors(address).await;
                    assert_in_flight_upload_keeps_error_json(address).await;
                }
            }
        }
        drop(proxies);
        server.abort();
        let _ = server.await;
        for name in ["inner", "outer", "asia2", "america"] {
            let errors = fs::read_to_string(root.join(name).join("error.log")).unwrap();
            // A client may cancel its upload after receiving a full 400.
            // Diagnose upstream failures separately from that client close.
            for line in errors.lines().filter(|line| {
                line.contains("while sending request to upstream")
                    || line.contains("while reading response header from upstream")
                    || line.contains("while reading upstream")
            }) {
                assert!(!line.contains("Broken pipe"), "{name}: {line}");
                assert!(!line.contains("reset by peer"), "{name}: {line}");
            }
            let access = fs::read_to_string(root.join(name).join("access.log")).unwrap();
            assert!(
                !access.lines().any(|line| line.starts_with("502 ")),
                "{name}: {access}"
            );
            eprintln!("{name} access:\n{access}");
            eprintln!("{name} errors:\n{errors}");
        }
    }

    #[tokio::test]
    async fn http_early_errors_have_complete_framing() {
        use axum::{Router, routing::put};
        use tokio::net::TcpListener;
        let app = Router::new()
            .route("/api/me/profile-image", put(put_profile_image_handler))
            .layer(Extension(session()))
            .with_state(context());
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        assert_http_early_errors(address).await;
        assert_in_flight_upload_keeps_error_json(address).await;
        assert_small_errors_preserve_keep_alive(address).await;
        server.abort();
        let _ = server.await;
    }
