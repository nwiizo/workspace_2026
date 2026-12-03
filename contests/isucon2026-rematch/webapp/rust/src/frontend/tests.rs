    use super::*;

    /// prune（ISUREAL_PRUNE_DISABLED_LAYERS=1）でも、RELAY 無しの直受け（EDGE_FRONTEND=1）は relay 層を残す
    #[test]
    #[ignore = "isolated process: sets ISUREAL_EDGE_FRONTEND"]
    fn edge_frontend_keeps_the_relay_layer_without_relay() {
        // SAFETY: this ignored test is invoked alone before any config-backed code.
        unsafe {
            std::env::remove_var("ISUREAL_RELAY");
            std::env::set_var("ISUREAL_EDGE_FRONTEND", "1");
        }
        assert!(RELAY.is_none());
        assert!(relay_enabled());
    }

    #[test]
    fn static_lookup_follows_try_files() {
        let mut files = HashMap::new();
        for (key, body) in [("/index.html", "index"), ("/assets/app.js", "js")] {
            files.insert(
                key.to_owned(),
                StaticFile {
                    content_type: content_type_for(key),
                    data: Bytes::from_static(body.as_bytes()),
                },
            );
        }
        let site = StaticSite { files };
        assert_eq!(site.lookup("/").unwrap().data, "index");
        assert_eq!(site.lookup("/assets/app.js").unwrap().data, "js");
        assert_eq!(
            site.lookup("/assets/app.js").unwrap().content_type,
            "application/javascript"
        );
        assert_eq!(
            site.lookup("/posts/abc").unwrap().data,
            "index",
            "SPA fallback"
        );
        assert_eq!(
            site.lookup("/index.html").unwrap().content_type,
            "text/html"
        );
    }

    #[test]
    fn reserved_paths_stay_with_the_api() {
        assert!(reserved_path("/api/me"));
        assert!(reserved_path("/api/unknown"));
        assert!(reserved_path("/_internal/blobs/x"));
        assert!(reserved_path("/_imgcache/private"));
        assert!(!reserved_path("/"));
        assert!(!reserved_path("/apix"));
        assert!(!reserved_path("/assets/app.js"));
    }

    #[test]
    fn static_loads_directory_recursively() {
        let dir = std::env::temp_dir().join(format!("isureal-static-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("index.html"), "<html>").unwrap();
        std::fs::write(dir.join("assets/x.css"), "body{}").unwrap();
        let site = StaticSite::load(&dir).unwrap();
        assert_eq!(site.files.len(), 2);
        assert_eq!(
            site.lookup("/assets/x.css").unwrap().content_type,
            "text/css"
        );
        assert_eq!(site.lookup("/nope").unwrap().data, "<html>");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn relay_routes_parse_method_prefix_and_origin() {
        let routes = parse_routes(
            "GET /api/memories=http://192.168.4.10:80, /_internal/blob=http://127.0.0.1:8098/",
        )
        .unwrap();
        assert_eq!(routes.len(), 2);
        assert_eq!(routes[0].method, Some(Method::GET));
        assert_eq!(routes[0].prefix, "/api/memories");
        assert_eq!(routes[0].origin, "http://192.168.4.10:80");
        assert_eq!(routes[1].method, None);
        assert_eq!(routes[1].origin, "http://127.0.0.1:8098");
        let relay = Relay {
            http: Client::builder(TokioExecutor::new()).build_http(),
            routes,
        };
        assert!(relay.route(&Method::GET, "/api/memories").is_some());
        assert!(
            relay
                .route(&Method::GET, "/api/memories/2026-11-08")
                .is_some()
        );
        assert!(relay.route(&Method::POST, "/api/memories").is_none());
        assert!(relay.route(&Method::PUT, "/_internal/blobs/abc").is_some());
        assert!(relay.route(&Method::POST, "/_internal/blob-gc").is_some());
        assert!(
            relay
                .route(&Method::GET, "/_internal/state/changes")
                .is_none()
        );
        assert!(relay.route(&Method::GET, "/api/me").is_none());
    }

    // G1：写しへの経路は完全一致（=）と先頭一致を書け、写しの印が付く。複製が戻した要求（*.isureal.internal）は送らない
    #[test]
    fn replica_routes_match_exact_paths_and_skip_replica_forwards() {
        let mut routes = parse_routes("GET /api/memories=http://192.168.4.10:80").unwrap();
        routes.extend(
            parse_routes_as(
                "GET =/api/me=http://192.168.4.10:8080,GET /api/feeds=http://192.168.4.10:8080",
                true,
            )
            .unwrap(),
        );
        let relay = Relay {
            http: Client::builder(TokioExecutor::new()).build_http(),
            routes,
        };
        let me = relay.route(&Method::GET, "/api/me").unwrap();
        assert!(me.replica && me.exact);
        assert_eq!(me.origin, "http://192.168.4.10:8080");
        assert!(relay.route(&Method::GET, "/api/me/export").is_none());
        assert!(relay.route(&Method::PATCH, "/api/me").is_none());
        let feeds = relay.route(&Method::GET, "/api/feeds/friends").unwrap();
        assert!(feeds.replica && !feeds.exact);
        assert!(!relay.route(&Method::GET, "/api/memories").unwrap().replica);

        let host = |value: &'static str| {
            let mut headers = axum::http::HeaderMap::new();
            headers.insert(axum::http::header::HOST, HeaderValue::from_static(value));
            headers
        };
        assert!(forwarded_by_replica(&host("asia.isureal.internal")));
        assert!(forwarded_by_replica(&host("europe.isureal.internal:8080")));
        assert!(!forwarded_by_replica(&host("isureal.example")));
        assert!(!forwarded_by_replica(&axum::http::HeaderMap::new()));
    }

    #[test]
    fn relay_rejects_bad_specs() {
        assert!(parse_routes("/api/x").is_err());
        assert!(parse_routes("api/x=http://h").is_err());
        assert!(parse_routes("/api/x=https://h").is_err());
        assert!(parse_routes("/api/x=http://h/path").is_err());
        assert!(parse_routes("/api/x=http://u@h").is_err());
        assert!(parse_routes("BAD METHOD /x=http://h").is_err());
    }

    #[test]
    fn batched_lines_from_every_thread_are_drained_whole() {
        let push = |tag: &'static str| {
            std::thread::spawn(move || {
                BATCH_LOCAL.with(|buffer| {
                    let mut buffer = buffer.lock().unwrap();
                    for n in 0..50 {
                        write_ltsv_line(&mut buffer, "t", 200, &Method::GET, &format!("/{tag}/{n}"), Duration::ZERO, Some(1), "JP", "ip", "0");
                    }
                });
            })
            .join()
            .unwrap();
        };
        push("a");
        push("b");
        let mut out = Vec::new();
        drain_batched(&mut out, &mut String::new());
        let text = String::from_utf8(out).unwrap();
        assert!(text.lines().filter(|line| line.contains("uri:/a/")).count() == 50);
        assert!(text.lines().filter(|line| line.contains("uri:/b/")).count() == 50);
        assert!(text.lines().all(|line| line.starts_with("time:t\tstatus:200\tmethod:GET\turi:/")));
        let mut again = Vec::new();
        drain_batched(&mut again, &mut String::new());
        assert!(again.is_empty(), "drained buffers are emptied");
    }

    #[test]
    fn ltsv_line_matches_nginx_keys() {
        let line = ltsv_line(
            "2026-11-08T02:13:55+00:00",
            200,
            &Method::GET,
            "/api/images/abc?exp=1&sig=x",
            Duration::from_micros(31_400),
            Some(515_123),
            "JP",
            "203.0.113.9",
            "0",
        );
        let fields: HashMap<&str, &str> = line
            .trim_end()
            .split('\t')
            .map(|field| field.split_once(':').unwrap())
            .collect();
        assert_eq!(fields["time"], "2026-11-08T02:13:55+00:00");
        assert_eq!(fields["status"], "200");
        assert_eq!(fields["method"], "GET");
        assert_eq!(fields["uri"], "/api/images/abc?exp=1&sig=x");
        assert_eq!(fields["reqtime"], "0.031");
        assert_eq!(fields["uptime"], "0.031");
        assert_eq!(fields["size"], "515123");
        assert_eq!(fields["cc"], "JP");
        assert_eq!(fields["cid"], "203.0.113.9");
        assert_eq!(fields["reqlen"], "0");
        for key in [
            "time", "status", "method", "uri", "reqtime", "uptime", "size", "cc", "uconnect",
            "uheader", "conn", "connreq", "cid", "reqlen",
        ] {
            assert!(fields.contains_key(key), "{key}");
        }
    }

    /// flush 先を共有する Write（BufWriter の後ろに置いて、flush された分だけが見える）
    #[derive(Clone, Default)]
    struct SharedSink(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

    impl std::io::Write for SharedSink {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl SharedSink {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    /// 条件がそろうまで待つ（決まった眠りでは負荷の高い hdymac で落ちた）。そろった時刻（started から）を返す
    fn wait_until(started: Instant, limit: Duration, done: impl Fn() -> bool) -> Option<Duration> {
        while started.elapsed() < limit {
            if done() {
                return Some(started.elapsed());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        done().then(|| started.elapsed())
    }

    /// V107 の反証：flush の間隔より少し短い間隔で 2 行目が来ても、1 行目は最初の行から間隔以内に書き出される。
    /// 正しければ約 1.0 秒、V107 の不具合（2 行目から数える）なら約 1.9 秒で書き出されるので、その間の 1.5 秒で分ける
    /// （hdymac の負荷でも落ちないよう、間隔を広げて余裕を 0.5 秒に）
    #[test]
    fn access_log_flushes_within_the_interval_from_the_first_pending_line() {
        let every = Duration::from_millis(1_000);
        let sink = SharedSink::default();
        let (tx, rx) = mpsc::sync_channel::<String>(16);
        let writer = std::io::BufWriter::with_capacity(1 << 20, sink.clone());
        let thread = std::thread::spawn(move || run_access_log_writer(&rx, writer, every, 1 << 20));
        let started = Instant::now();
        tx.send("first\n".to_owned()).unwrap();
        std::thread::sleep(Duration::from_millis(900));
        tx.send("second\n".to_owned()).unwrap();
        let flushed = wait_until(started, Duration::from_secs(10), || {
            sink.text().contains("first\n")
        })
        .expect("first line is flushed");
        assert!(flushed >= every, "not before the interval: {flushed:?}");
        assert!(
            flushed < Duration::from_millis(1_500),
            "first line must be flushed about {every:?} after it arrived, not after the second line: {flushed:?}"
        );
        assert!(
            wait_until(started, Duration::from_secs(10), || sink.text().contains("second\n"))
                .is_some(),
            "{:?}",
            sink.text()
        );
        // byte threshold: a line that reaches the threshold is flushed at once (the interval is 60s)
        let (tx2, rx2) = mpsc::sync_channel::<String>(16);
        let sink2 = SharedSink::default();
        let writer2 = std::io::BufWriter::with_capacity(1 << 20, sink2.clone());
        let thread2 = std::thread::spawn(move || {
            run_access_log_writer(&rx2, writer2, Duration::from_secs(60), 8)
        });
        let started2 = Instant::now();
        tx2.send("0123456789\n".to_owned()).unwrap();
        assert!(
            wait_until(started2, Duration::from_secs(10), || sink2.text() == "0123456789\n")
                .is_some(),
            "{:?}",
            sink2.text()
        );
        drop(tx2);
        thread2.join().unwrap();
        // closing the channel flushes what is left
        tx.send("third\n".to_owned()).unwrap();
        drop(tx);
        thread.join().unwrap();
        assert!(sink.text().ends_with("third\n"), "{:?}", sink.text());
    }
