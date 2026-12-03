    /// 検証用：`ISUREAL_TEST_PG_URL`（001〜003 を流した PG）に対し、全接続で温めが成功し、書き込みが残らないこと
    #[tokio::test]
    #[ignore = "needs ISUREAL_TEST_PG_URL pointing at a PG with sql/001-003 applied"]
    async fn warms_every_connection_and_leaves_no_rows() {
        let url = std::env::var("ISUREAL_TEST_PG_URL").expect("ISUREAL_TEST_PG_URL");
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(6)
            .connect(&url)
            .await
            .unwrap();
        let (ok, bad) = super::warm_pool(&pool).await;
        assert_eq!((ok, bad), (6, 0));
        let rows: i64 = sqlx::query_scalar(
            "SELECT (SELECT count(*) FROM users) + (SELECT count(*) FROM posts) + (SELECT count(*) FROM posting_windows)
             + (SELECT count(*) FROM image_objects) + (SELECT count(*) FROM friendships) + (SELECT count(*) FROM friend_requests)
             + (SELECT count(*) FROM realmojis) + (SELECT count(*) FROM comments) + (SELECT count(*) FROM follows)
             + (SELECT count(*) FROM login_sessions)",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(rows, 0);
    }
