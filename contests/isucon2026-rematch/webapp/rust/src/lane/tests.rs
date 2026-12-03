    use super::*;

    use axum::body::Body;
    use axum::middleware::from_fn_with_state;
    use axum::routing::get;

    #[test]
    fn classifies_bulk_reads() {
        for path in ["/api/me/export", "/api/feeds/friends-of-friends"] {
            assert!(is_bulk(&Method::GET, path), "{path}");
        }
        for path in [
            "/api/relationships/friends",
            "/api/relationships/following",
            "/api/relationships/followers",
            "/api/relationships/outgoing-requests",
            "/api/relationships/incoming-requests",
            "/api/feeds/friends",
            "/api/feeds/public",
            "/api/posting-window/current",
            "/api/posts/me/current",
            "/api/posts/abc",
            "/api/images/abc",
            "/api/notifications",
            "/api/users/abc",
            "/api/me",
            "/api/memories",
            "/api/memories/2026-11-07",
            "/api/users",
        ] {
            assert!(!is_bulk(&Method::GET, path), "{path}");
        }
        assert!(!is_bulk(&Method::POST, "/api/posts"));
        assert!(!is_bulk(&Method::DELETE, "/api/memories"));
    }

    #[test]
    fn disabled_settings() {
        let settings = BulkSettings::from_env(5);
        assert!(
            !settings.enabled(),
            "too few connections leave no bulk pool"
        );
    }

    fn thread_name() -> String {
        std::thread::current().name().unwrap_or_default().to_owned()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn priority_io_owns_setup_and_http_but_keeps_detached_writes() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};
        use tokio::sync::{Notify, RwLock};

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("test-region-io")
            .enable_all()
            .build()
            .unwrap();
        for io_priority in [false, true] {
            let selected = io_priority.then_some(runtime.handle());
            // mainと同じspawn_onで、サーバー準備と待受を別々に開始する。
            let (listener, setup_thread) = spawn_on(selected, async {
                (
                    TcpListener::bind("127.0.0.1:0").await.unwrap(),
                    thread_name(),
                )
            })
            .await
            .unwrap();
            assert_eq!(setup_thread == "test-region-io", io_priority);
            let address = listener.local_addr().unwrap();
            let gate = Arc::new(RwLock::new(()));
            let started = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let written = Arc::new(AtomicBool::new(false));
            let write = {
                let (gate, started, release, written) = (
                    gate.clone(),
                    started.clone(),
                    release.clone(),
                    written.clone(),
                );
                move || {
                    let (gate, started, release, written) = (
                        gate.clone(),
                        started.clone(),
                        release.clone(),
                        written.clone(),
                    );
                    async move {
                        let _guard = gate.read().await;
                        started.notify_one();
                        release.notified().await;
                        written.store(true, Ordering::Release);
                        StatusCode::CREATED
                    }
                }
            };
            let app = Router::new()
                // ここにはhandlerの移送を付けず、HTTP接続を動かすruntimeそのものを見る。
                .route("/probe", get(|| async { thread_name() }))
                .route(
                    "/write",
                    axum::routing::post(write).route_layer(from_fn_with_state(
                        Some(runtime.handle().clone()),
                        crate::server::run_to_completion,
                    )),
                );
            let server = spawn_on(selected, async move {
                axum::serve(listener, app).await.unwrap()
            });
            let mut probe = TcpStream::connect(address).await.unwrap();
            probe
                .write_all(b"GET /probe HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let mut response = String::new();
            tokio::time::timeout(
                std::time::Duration::from_secs(2),
                probe.read_to_string(&mut response),
            )
            .await
            .unwrap()
            .unwrap();
            assert!(response.starts_with("HTTP/1.1 200"));
            assert_eq!(response.ends_with("test-region-io"), io_priority);

            let mut client = TcpStream::connect(address).await.unwrap();
            client
                .write_all(b"POST /write HTTP/1.1\r\nHost: test\r\nContent-Length: 0\r\n\r\n")
                .await
                .unwrap();
            tokio::time::timeout(std::time::Duration::from_secs(2), started.notified())
                .await
                .unwrap();
            drop(client);
            assert!(
                gate.try_write().is_err(),
                "initialize must still wait for the write"
            );
            release.notify_one();
            let _initialize = tokio::time::timeout(std::time::Duration::from_secs(2), gate.write())
                .await
                .unwrap();
            assert!(
                written.load(Ordering::Acquire),
                "the write completes despite disconnect"
            );
            server.abort();
            let _ = server.await;
        }
        runtime.shutdown_background();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn bulk_requests_run_on_bulk_runtime() {
        let handle = build_runtime(BulkSettings {
            threads: 1,
            db_conns: 1,
            nice: 5,
        });
        let routes = || {
            Router::new()
                .route("/api/me/export", get(|| async { thread_name() }))
                .route("/api/feeds/friends", get(|| async { thread_name() }))
                .route("/api/images/{id}", get(|| async { thread_name() }))
        };
        let call = |app: Router, path: &'static str| async move {
            let response = app
                .oneshot(Request::get(path).body(Body::empty()).unwrap())
                .await
                .unwrap();
            let body = http_body_util::BodyExt::collect(response.into_body())
                .await
                .unwrap()
                .to_bytes();
            String::from_utf8(body.to_vec()).unwrap()
        };
        for images in [false, true] {
            let lane = Some(Arc::new(BulkLane {
                handle: handle.clone(),
                router: routes(),
                images,
            }));
            let app = routes().layer(from_fn_with_state(lane, bulk_dispatch));
            assert_eq!(call(app.clone(), "/api/me/export").await, "isureal-bulk");
            assert_ne!(call(app.clone(), "/api/feeds/friends").await, "isureal-bulk");
            // E496：画像の GET は images のときだけ隔離する
            assert_eq!(
                call(app, "/api/images/x").await == "isureal-bulk",
                images,
                "images={images}"
            );
        }
    }
