    use axum::response::IntoResponse;
    use futures_util::stream;

    use super::*;

    #[test]
    fn query_has_each_once_matches_parse_query() {
        for query in [
            "", "exp=1&sig=a", "sig=a&exp=1", "exp=1", "exp=1&sig=a&exp=2", "exp=1&sig=a&sig=",
            "exp=1&&sig=a&", "exp&sig", "%65xp=1&sig=a", "%65XP=1&sig=a", "EXP=1&sig=a",
            "exp=1;&sig=a", "exp=%zz&sig=a", "exp=1&sig=%4", "ex%70=1&s%69g=2", "e+xp=1&sig=a",
            "exp=1&sig=a&other=%", "exp=1&sig=a&x=;", "exp%00=1&sig=a", "exp=1&sig=a&%ff=1",
            "exp=+&sig=%2B", "=&exp=1&sig=a", "exp==&sig==",
        ] {
            let old = parse_query(query).is_ok_and(|values| {
                values.get("exp").map(Vec::len) == Some(1) && values.get("sig").map(Vec::len) == Some(1)
            });
            assert_eq!(query_has_each_once(query, "exp", "sig"), old, "{query:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn post_body_idle_deadline_resets_when_bytes_arrive() {
        let chunks = [b"first".as_slice(), b"second", b"third"].into_iter();
        let stream = stream::unfold(chunks, |mut chunks| async move {
            let chunk = chunks.next()?;
            tokio::time::sleep(Duration::from_secs(59)).await;
            Some((Ok::<_, Infallible>(Bytes::from_static(chunk)), chunks))
        });
        let started = tokio::time::Instant::now();
        let body = read_post_body(Body::from_stream(stream), &Default::default()).await.unwrap();
        assert_eq!(body, b"firstsecondthird".as_slice());
        assert!(started.elapsed() >= Duration::from_secs(177));
    }

    #[tokio::test(start_paused = true)]
    async fn post_body_idle_after_partial_data_returns_408() {
        let partial = stream::once(async { Ok::<_, Infallible>(Bytes::from_static(b"partial")) });
        let body = Body::from_stream(partial.chain(stream::pending()));
        let started = tokio::time::Instant::now();
        let error = read_post_body(body, &Default::default()).await.unwrap_err();
        assert_eq!(error.into_response().status(), StatusCode::REQUEST_TIMEOUT);
        assert_eq!(started.elapsed(), POST_BODY_IDLE_TIMEOUT);
    }

    #[tokio::test(start_paused = true)]
    async fn empty_chunks_do_not_extend_post_body_idle_deadline() {
        let stream = stream::unfold((), |()| async {
            tokio::time::sleep(Duration::from_secs(40)).await;
            Some((Ok::<_, Infallible>(Bytes::new()), ()))
        });
        let started = tokio::time::Instant::now();
        let error = read_post_body(Body::from_stream(stream), &Default::default()).await.unwrap_err();
        assert_eq!(error.into_response().status(), StatusCode::REQUEST_TIMEOUT);
        assert_eq!(started.elapsed(), POST_BODY_IDLE_TIMEOUT);
    }

    #[tokio::test]
    async fn post_body_preserves_empty_single_chunk_and_transport_errors() {
        assert!(read_post_body(Body::empty(), &Default::default()).await.unwrap().is_empty());
        let bytes = Bytes::from_static(b"single chunk");
        let result = read_post_body(Body::from(bytes.clone()), &Default::default()).await.unwrap();
        assert_eq!(result, bytes);
        assert_eq!(result.as_ptr(), bytes.as_ptr(), "one chunk needs no copy");
        let failed = stream::once(async {
            Err::<Bytes, _>(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "partial body",
            ))
        });
        let error = read_post_body(Body::from_stream(failed), &Default::default()).await.unwrap_err();
        assert_eq!(error.into_response().status(), StatusCode::BAD_REQUEST);
    }
