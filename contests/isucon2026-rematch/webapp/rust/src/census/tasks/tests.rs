    use super::*;

    #[tokio::test]
    async fn read_window_gauges_follow_live_io_growth_shrink_and_drop() {
        use tokio::io::AsyncReadExt;
        static COUNT: Counter = Counter::new();
        let make_io = || TrackedIo {
            inner: io::Cursor::new(vec![0x55; 256 * 1024]),
            _guard: Some(COUNT.enter()),
            read_chunk: Some(32 * 1024),
        };
        let mut large = make_io();
        let mut small = make_io();
        let mut buffer = vec![0; 128 * 1024];
        assert_eq!(large.read(&mut buffer).await.unwrap(), 32 * 1024);
        // Observe before Take caps the physical read; repeating the same offer
        // must not count its bytes or its connection a second time.
        assert_eq!(large.read(&mut buffer).await.unwrap(), 32 * 1024);
        assert_eq!(small.read(&mut buffer[..8192]).await.unwrap(), 8192);
        assert_eq!(
            COUNT.last_read_windows.load(Ordering::Relaxed),
            128 * 1024 + 8192
        );
        assert_eq!(COUNT.read_windows_gt64k.load(Ordering::Relaxed), 1);
        large.read_exact(&mut buffer[..32 * 1024]).await.unwrap();
        assert_eq!(
            COUNT.last_read_windows.load(Ordering::Relaxed),
            32 * 1024 + 8192
        );
        assert_eq!(COUNT.read_windows_gt64k.load(Ordering::Relaxed), 0);
        drop(large);
        assert_eq!(COUNT.last_read_windows.load(Ordering::Relaxed), 8192);
        drop(small);
        assert_eq!(COUNT.last_read_windows.load(Ordering::Relaxed), 0);
        assert_eq!(COUNT.live.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn pending_read_window_remains_until_the_connection_is_dropped() {
        static COUNT: Counter = Counter::new();
        let (inner, _peer) = tokio::io::duplex(16);
        let mut io = TrackedIo {
            inner,
            _guard: Some(COUNT.enter()),
            read_chunk: None,
        };
        let mut storage = vec![0; 128 * 1024];
        let mut buffer = ReadBuf::new(&mut storage);
        buffer.advance(32 * 1024);
        std::future::poll_fn(|cx| {
            assert!(Pin::new(&mut io).poll_read(cx, &mut buffer).is_pending());
            Poll::Ready(())
        })
        .await;
        assert_eq!(COUNT.last_read_windows.load(Ordering::Relaxed), 96 * 1024);
        assert_eq!(COUNT.read_windows_gt64k.load(Ordering::Relaxed), 1);
        drop(io);
        assert_eq!(COUNT.last_read_windows.load(Ordering::Relaxed), 0);
        assert_eq!(COUNT.read_windows_gt64k.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn task_count_releases_on_completion_abort_and_unpolled_drop() {
        static COUNT: Counter = Counter::new();
        let task = tracked(async { 7 }, Some(COUNT.enter()));
        assert_eq!(COUNT.live.load(Ordering::Relaxed), 1);
        assert_eq!(task.await, 7);
        assert_eq!(COUNT.live.load(Ordering::Relaxed), 0);

        let task = tracked(std::future::pending::<()>(), Some(COUNT.enter()));
        drop(task);
        assert_eq!(COUNT.live.load(Ordering::Relaxed), 0);

        let task = tokio::spawn(tracked(std::future::pending::<()>(), Some(COUNT.enter())));
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        assert_eq!(COUNT.live.load(Ordering::Relaxed), 0);

        let task = tokio::spawn(tracked(async { panic!("test panic") }, Some(COUNT.enter())));
        assert!(task.await.unwrap_err().is_panic());
        assert_eq!(COUNT.live.load(Ordering::Relaxed), 0);
        assert_eq!(COUNT.started.load(Ordering::Relaxed), 4);
    }

    #[tokio::test]
    async fn connection_count_covers_idle_and_io_without_early_release() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        static COUNT: Counter = Counter::new();
        let (inner, mut peer) = tokio::io::duplex(32);
        let mut io = TrackedIo {
            inner,
            _guard: Some(COUNT.enter()),
            read_chunk: None,
        };
        assert_eq!(COUNT.live.load(Ordering::Relaxed), 1);
        assert_eq!(io.is_write_vectored(), io.inner.is_write_vectored());
        io.write_all(b"response").await.unwrap();
        io.flush().await.unwrap();
        let mut response = [0; 8];
        peer.read_exact(&mut response).await.unwrap();
        assert_eq!(&response, b"response");
        peer.write_all(b"next").await.unwrap();
        let mut request = [0; 4];
        io.read_exact(&mut request).await.unwrap();
        assert_eq!(&request, b"next");
        io.shutdown().await.unwrap();
        assert_eq!(COUNT.live.load(Ordering::Relaxed), 1);
        drop(io);
        assert_eq!(COUNT.live.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn tracked_listener_preserves_http_keep_alive_and_peer_address() {
        use axum::extract::ConnectInfo;
        use axum::serve::ListenerExt;
        use std::net::SocketAddr;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let listener = TrackedListener::new(listener, address.port()).tap_io(|tcp| {
            tcp.inner.set_nodelay(true).unwrap();
        });
        let app = axum::Router::new().route(
            "/",
            axum::routing::get(|ConnectInfo(peer): ConnectInfo<SocketAddr>| async move {
                peer.to_string()
            }),
        );
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .await
            .unwrap();
        });
        let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
        let peer = client.local_addr().unwrap().to_string();
        // 同じ接続で2要求。2件目だけcloseし、1件目でkeep-aliveを壊していないことを確かめる。
        client.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\nGET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await.unwrap();
        let mut response = String::new();
        tokio::time::timeout(
            std::time::Duration::from_secs(2),
            client.read_to_string(&mut response),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(response.matches("HTTP/1.1 200 OK").count(), 2, "{response}");
        assert_eq!(response.matches(&peer).count(), 2, "{response}");
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn read_chunk_limits_each_read_without_limiting_the_body() {
        use tokio::io::AsyncReadExt;
        let input: Vec<u8> = (0..4096).map(|i| (i % 251) as u8).collect();
        let mut reader = TrackedIo {
            inner: io::Cursor::new(input.clone()),
            _guard: None,
            read_chunk: Some(17),
        };
        let mut buffer = [0; 256];
        let mut output = Vec::new();
        loop {
            let size = reader.read(&mut buffer).await.unwrap();
            assert!(size <= 17, "read {size} bytes in one call");
            if size == 0 {
                break;
            }
            output.extend_from_slice(&buffer[..size]);
        }
        assert_eq!(output, input);
    }

    #[tokio::test]
    async fn read_chunk_keeps_large_headers_body_and_next_request_valid() {
        use axum::serve::ListenerExt;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let mut listener = TrackedListener::new(listener, address.port());
        listener.read_chunk = Some(32 * 1024);
        let listener = listener.tap_io(|tcp| {
            tcp.inner.set_nodelay(true).unwrap();
        });
        let app = axum::Router::new().route(
            "/",
            axum::routing::post(
                |headers: axum::http::HeaderMap, body: axum::body::Body| async move {
                    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                    assert!(body.iter().all(|byte| *byte == 0x55));
                    format!("body={} header={}", body.len(), headers["x-large"].len())
                },
            )
            .get(|| async { "next request" }),
        );
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let run = async {
            let mut client = tokio::net::TcpStream::connect(address).await.unwrap();
            let large_header = "a".repeat(96 * 1024);
            let request = format!(
                "POST / HTTP/1.1\r\nHost: localhost\r\nX-Large: {large_header}\r\nContent-Length: 4194304\r\n\r\n"
            );
            client.write_all(request.as_bytes()).await.unwrap();
            client
                .write_all(&vec![0x55; 4 * 1024 * 1024])
                .await
                .unwrap();
            client
                .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let mut response = String::new();
            client.read_to_string(&mut response).await.unwrap();
            assert_eq!(response.matches("HTTP/1.1 200 OK").count(), 2, "{response}");
            assert!(response.contains("body=4194304 header=98304"), "{response}");
            assert!(response.contains("next request"), "{response}");
        };
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), run).await;
        server.abort();
        let _ = server.await;
        result.unwrap();
    }
