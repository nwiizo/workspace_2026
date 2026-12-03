    use super::*;

    fn id(n: u128) -> u128 {
        n
    }

    #[test]
    fn uuid_accepts_only_canonical_lowercase() {
        let canonical = "0189f7d2-6c1e-7a2b-9c3d-4e5f60718293";
        assert!(uuid(canonical).is_some());
        assert!(uuid(&canonical.to_uppercase()).is_none());
        assert!(uuid("0189f7d26c1e7a2b9c3d4e5f60718293").is_none());
        assert!(uuid("p001").is_none());
    }

    #[test]
    fn revoke_removes_post_image_and_its_realmojis() {
        let mut built = Built::default();
        let a = built.users.intern("a");
        let b = built.users.intern("b");
        built.add(id(1), Entry { post: id(10), owner: a, post_author: a, realmoji: false });
        built.add(id(2), Entry { post: id(10), owner: b, post_author: a, realmoji: true });
        built.add(id(3), Entry { post: id(11), owner: a, post_author: a, realmoji: false });
        built.remove_post(id(10), true);
        assert!(built.entries.contains_key(&id(1)));
        assert!(!built.entries.contains_key(&id(2)));
        built.remove_post(id(10), false);
        assert!(!built.entries.contains_key(&id(1)));
        assert!(built.entries.contains_key(&id(3)));
        assert!(!built.by_post.contains_key(&id(10)));
    }

    #[test]
    fn revocations_during_build_are_remembered() {
        let mut index = ImageIndex {
            building: Some(HashSet::new()),
            ..Default::default()
        };
        let post = "0189f7d2-6c1e-7a2b-9c3d-4e5f60718293";
        index.revoke(post, true);
        assert!(index.building.as_ref().unwrap().contains(&uuid(post).unwrap()));
    }

    /// 境界：本番規模の 3 表（image_directory 約 184 万行・投稿 70 万・RealMoji 100 万）で構築している間も、
    /// 他のタスク（5ms の sleep と SELECT 1）が止まらないこと。両方式の最大の遅れと所要を出す。
    /// INDEX_STALL_TEST_DATABASE_URL=… cargo test --lib image_index_build_keeps_runtime_responsive -- --ignored --nocapture
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    #[ignore = "requires INDEX_STALL_TEST_DATABASE_URL with production-scale image_directory/posts/realmojis"]
    async fn image_index_build_keeps_runtime_responsive() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::{Duration, Instant};
        let url = std::env::var("INDEX_STALL_TEST_DATABASE_URL").unwrap();
        let db = sqlx::postgres::PgPoolOptions::new()
            .max_connections(12)
            .connect(&url)
            .await
            .unwrap();
        for blocking in [false, true, false, true] {
            let done = Arc::new(AtomicBool::new(false));
            let probes: Vec<_> = (0..8)
                .map(|_| {
                    let (db, done) = (db.clone(), Arc::clone(&done));
                    tokio::spawn(async move {
                        let (mut sleep_lag, mut query) = (Duration::ZERO, Duration::ZERO);
                        while !done.load(Ordering::Acquire) {
                            let at = Instant::now();
                            tokio::time::sleep(Duration::from_millis(5)).await;
                            sleep_lag = sleep_lag
                                .max(at.elapsed().saturating_sub(Duration::from_millis(5)));
                            let at = Instant::now();
                            sqlx::query("SELECT 1").execute(&db).await.unwrap();
                            query = query.max(at.elapsed());
                        }
                        (sleep_lag, query)
                    })
                })
                .collect();
            tokio::time::sleep(Duration::from_millis(200)).await;
            let (tx, rx) = tokio::sync::oneshot::channel();
            let started = Instant::now();
            spawn_build(db.clone(), blocking, move |built| {
                let _ = tx.send(built.map(|built| built.entries.len()));
            });
            let images = rx.await.unwrap().unwrap();
            let elapsed = started.elapsed();
            done.store(true, Ordering::Release);
            let (mut sleep_lag, mut query) = (Duration::ZERO, Duration::ZERO);
            for probe in probes {
                let (s, q) = probe.await.unwrap();
                sleep_lag = sleep_lag.max(s);
                query = query.max(q);
            }
            eprintln!(
                "blocking={blocking} images={images} build={elapsed:.2?} max_sleep_lag={sleep_lag:.2?} max_select1={query:.2?}"
            );
            assert!(images > 0);
            if blocking {
                assert!(
                    sleep_lag < Duration::from_millis(100),
                    "runtime stalled {sleep_lag:?}"
                );
            }
        }
    }
