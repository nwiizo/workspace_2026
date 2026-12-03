    use super::*;
    use sqlx::postgres::PgPoolOptions;

    // E508：欧米の待受は `{env}_EDGE` があれば別のプール、無ければ asia と同じ専用プール（どちらも無ければ渡したプール）
    #[tokio::test]
    async fn side_pools_split_edge_listeners_only_when_configured() {
        static SPLIT: SidePools = SidePools::new("ISUREAL_TEST_SIDE_SPLIT_CONNS", "test-split");
        static SHARED: SidePools = SidePools::new("ISUREAL_TEST_SIDE_SHARED_CONNS", "test-shared");
        static NONE: SidePools = SidePools::new("ISUREAL_TEST_SIDE_NONE_CONNS", "test-none");
        // SAFETY: このテストだけが使う名前の環境変数で、読むのは同じテストのプールの作成だけ
        unsafe {
            std::env::set_var("ISUREAL_TEST_SIDE_SPLIT_CONNS", "3");
            std::env::set_var("ISUREAL_TEST_SIDE_SPLIT_CONNS_EDGE", "2");
            std::env::set_var("ISUREAL_TEST_SIDE_SHARED_CONNS", "4");
        }
        let db = PgPoolOptions::new()
            .connect_lazy("postgres://test-only@127.0.0.1:1/unused")
            .unwrap();
        let asia = SPLIT.pick(&db, "asia");
        assert_eq!(asia.options().get_max_connections(), 3);
        assert_eq!(SPLIT.pick(&db, "europe").options().get_max_connections(), 2);
        assert_eq!(
            SPLIT.pick(&db, "america").options().get_max_connections(),
            2
        );
        assert!(std::ptr::eq(SPLIT.main().unwrap(), asia));
        assert_eq!(
            SHARED.pick(&db, "europe").options().get_max_connections(),
            4
        );
        assert!(std::ptr::eq(
            SHARED.pick(&db, "asia"),
            SHARED.pick(&db, "europe")
        ));
        assert!(std::ptr::eq(NONE.pick(&db, "europe"), &db));
        assert!(NONE.main().is_none());
        // E537：借りるのは欧米の別のプールが尽きたときだけ（まだ開いていない遅延接続のプールは尽きていない）
        assert!(std::ptr::eq(
            SPLIT.pick_lending(&db, "europe", 1),
            SPLIT.pick(&db, "europe")
        ));
        assert!(std::ptr::eq(SPLIT.pick_lending(&db, "asia", 1), asia));
        assert!(std::ptr::eq(
            SPLIT.pick_lending(&db, "europe", 0),
            SPLIT.pick(&db, "europe")
        ));
    }
