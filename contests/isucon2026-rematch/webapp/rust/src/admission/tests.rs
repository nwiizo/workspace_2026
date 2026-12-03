    use super::*;

    #[test]
    fn history_rate_by_day_follows_the_asia_day() {
        let rates = parse_rate_by_day("0,0,0,0,300,100");
        assert_eq!(rates.len(), 6);
        assert_eq!(interval_for_day(&rates, 0), None);
        assert_eq!(interval_for_day(&rates, 4), None);
        assert_eq!(
            interval_for_day(&rates, 5),
            Some(Duration::from_secs_f64(1.0 / 300.0))
        );
        assert_eq!(
            interval_for_day(&rates, 6),
            Some(Duration::from_secs_f64(1.0 / 100.0))
        );
        assert_eq!(interval_for_day(&rates, 9), interval_for_day(&rates, 6));
        assert_eq!(interval_for_day(&[], 5), None);

        let date = |day| chrono::NaiveDate::from_ymd_opt(2026, 11, day).unwrap();
        assert_eq!(next_day((None, 0), date(10)), 1);
        assert_eq!(next_day((Some(date(10)), 1), date(11)), 2);
        assert_eq!(next_day((Some(date(14)), 5), date(15)), 6);
        assert_eq!(next_day((Some(date(15)), 6), date(10)), 1);
        assert_eq!(next_day((Some(date(15)), 6), date(15)), 6);
    }

    // 延長戦 13：既定では asia だけを絞り、欧米は流量の門を素通りする（試験の環境は流量・枠とも無効）
    #[tokio::test]
    async fn history_throttle_applies_to_asia_only_by_default() {
        assert!(throttled("asia"));
        assert!(!throttled("europe"));
        assert!(!throttled("america"));
        history_gate("europe").await;
        assert!(history("america").await.is_none());
    }

    use axum::Router;
    use axum::body::{Body, Bytes};
    use axum::http::{Request, StatusCode};
    use axum::routing::put;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tower::ServiceExt;

    #[tokio::test]
    async fn profile_budget_waits_before_reading_and_releases_after_response() {
        // 長さ不明の本文は最大の重み。予算を全て持つ間は本文をpollせず待つ。
        let held = PROFILE_UPLOADS.acquire_many(PROFILE_BUDGET).await.unwrap();
        let polls = Arc::new(AtomicUsize::new(0));
        let observed = polls.clone();
        let body = Body::from_stream(futures_util::stream::once(async move {
            observed.fetch_add(1, Ordering::SeqCst);
            Ok::<_, std::io::Error>(Bytes::from_static(b"body"))
        }));
        let router = Router::new()
            .route("/", put(|_: Bytes| async { StatusCode::NO_CONTENT }))
            .layer(axum::middleware::from_fn(profile_image));
        let response = router.oneshot(
            Request::builder()
                .method("PUT")
                .uri("/")
                .body(body)
                .unwrap(),
        );
        tokio::pin!(response);
        assert!(futures_util::poll!(response.as_mut()).is_pending());
        assert_eq!(polls.load(Ordering::SeqCst), 0);
        drop(held);
        assert_eq!(response.await.unwrap().status(), StatusCode::NO_CONTENT);
        assert_eq!(polls.load(Ordering::SeqCst), 1);
        assert_eq!(PROFILE_UPLOADS.available_permits(), PROFILE_BUDGET as usize);

        // 最大本文7本分を占有中でも、宣言の小さい正規サイズの画像は待たずに入れる（件数8本では待った）。
        let held = PROFILE_UPLOADS
            .acquire_many(7 * PROFILE_MAX_UNITS)
            .await
            .unwrap();
        // 64本が同時に枠内にいないとbarrierを越えられない（件数8本なら timeout で失敗する）。
        let barrier = Arc::new(tokio::sync::Barrier::new(64));
        let router = Router::new()
            .route(
                "/",
                put(move |_: Bytes| {
                    let barrier = barrier.clone();
                    async move {
                        barrier.wait().await;
                        StatusCode::NO_CONTENT
                    }
                }),
            )
            .layer(axum::middleware::from_fn(profile_image));
        let len = 200 * 1024;
        let responses = (0..64).map(|_| {
            router.clone().oneshot(
                Request::builder()
                    .method("PUT")
                    .uri("/")
                    .header("content-length", len)
                    .body(Body::from(vec![0u8; len]))
                    .unwrap(),
            )
        });
        let responses = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            futures_util::future::join_all(responses),
        )
        .await
        .expect("small uploads must be admitted together");
        for response in responses {
            assert_eq!(response.unwrap().status(), StatusCode::NO_CONTENT);
        }
        drop(held);
        assert_eq!(PROFILE_UPLOADS.available_permits(), PROFILE_BUDGET as usize);
    }

    #[test]
    fn profile_weight_follows_declared_length_and_keeps_maximum_bound() {
        use axum::http::HeaderMap;
        let weight = |pairs: &[(&str, &str)]| {
            let mut headers = HeaderMap::new();
            for (name, value) in pairs {
                headers.append(
                    axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                    value.parse().unwrap(),
                );
            }
            profile_weight(&headers)
        };
        assert_eq!(weight(&[("content-length", "0")]), PROFILE_OVERHEAD_UNITS);
        assert_eq!(
            weight(&[("content-length", "1")]),
            1 + PROFILE_OVERHEAD_UNITS
        );
        assert_eq!(
            weight(&[("content-length", "65536")]),
            1 + PROFILE_OVERHEAD_UNITS
        );
        assert_eq!(
            weight(&[("content-length", "65537")]),
            2 + PROFILE_OVERHEAD_UNITS
        );
        assert_eq!(weight(&[("content-length", "33554432")]), PROFILE_MAX_UNITS);
        // 長さ不明・不正・重複・TE付きは従来どおり最大本文1本分（最大本文は同時8本のまま）。
        assert_eq!(weight(&[]), PROFILE_MAX_UNITS);
        assert_eq!(weight(&[("content-length", "33554433")]), PROFILE_MAX_UNITS);
        assert_eq!(weight(&[("content-length", "-1")]), PROFILE_MAX_UNITS);
        assert_eq!(
            weight(&[("content-length", "1"), ("content-length", "1")]),
            PROFILE_MAX_UNITS
        );
        assert_eq!(
            weight(&[("content-length", "1"), ("transfer-encoding", "chunked")]),
            PROFILE_MAX_UNITS
        );
        assert_eq!(PROFILE_BUDGET, 8 * PROFILE_MAX_UNITS);
        // 200KiBの画像なら同時に数百本入れる。
        assert!(PROFILE_BUDGET / weight(&[("content-length", "204800")]) >= 500);
    }
