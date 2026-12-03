    use std::io;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::task::Poll;
    use std::time::Duration;

    use axum::body::{Body, Bytes};
    use futures_util::stream;

    use super::*;

    #[test]
    fn listener_kind_follows_the_port() {
        assert_eq!(ListenerKind::of_listen_address("0.0.0.0:80"), ListenerKind::Direct);
        assert_eq!(ListenerKind::of_listen_address("[::]:80"), ListenerKind::Direct);
        for address in ["0.0.0.0:8080", "127.0.0.1:8080", "0.0.0.0:8081", "0.0.0.0:8082", "bad"] {
            assert_eq!(ListenerKind::of_listen_address(address), ListenerKind::Proxied, "{address}");
        }
    }

    fn profile_put(body: Body, kind: Option<ListenerKind>) -> Request {
        let mut req = Request::builder()
            .method("PUT")
            .uri("/api/me/profile-image")
            .body(body)
            .unwrap();
        if let Some(kind) = kind {
            req.extensions_mut().insert(kind);
        }
        req
    }

    #[test]
    fn tail_is_drained_on_every_listener() {
        for kind in [None, Some(ListenerKind::Proxied), Some(ListenerKind::Direct)] {
            assert_eq!(RejectedTail::of_request(&profile_put(Body::empty(), kind)), RejectedTail::Drain);
        }
    }

    /// 本文の chunk を数え、drop を記録する stream。`chunks` 個を返した後は、`ends` なら終わり、
    /// そうでなければ永久に Pending（送信側が送り続ける大きい本文）。
    fn counting_body(
        chunk: usize,
        chunks: usize,
        ends: bool,
        polls: Arc<AtomicUsize>,
        dropped: Arc<AtomicBool>,
    ) -> Body {
        struct DropFlag(Arc<AtomicBool>);
        impl Drop for DropFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let flag = DropFlag(dropped);
        let data = stream::poll_fn(move |_| {
            let _keep = &flag;
            let n = polls.fetch_add(1, Ordering::SeqCst);
            if n < chunks {
                Poll::Ready(Some(Ok::<_, io::Error>(Bytes::from(vec![0u8; chunk]))))
            } else if ends {
                Poll::Ready(None)
            } else {
                Poll::Pending
            }
        });
        Body::from_stream(data)
    }

    #[tokio::test(start_paused = true)]
    async fn direct_tail_is_drained_like_the_proxied_one() {
        let polls = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let body = counting_body(32 * 1024, 100, false, polls.clone(), dropped.clone());
        drain_rejected_request(profile_put(body, Some(ListenerKind::Direct)));
        tokio::time::sleep(Duration::from_millis(10)).await;
        // 100 chunk を全部読んでから Pending で止まる（30 秒の上限まで保持）
        assert_eq!(polls.load(Ordering::SeqCst), 101);
        assert!(!dropped.load(Ordering::SeqCst));
        tokio::time::sleep(REJECTED_TAIL_DRAIN + Duration::from_millis(10)).await;
        tokio::task::yield_now().await;
        assert!(dropped.load(Ordering::SeqCst), "dropped after the drain limit");
    }

    fn with_length(len: u64) -> axum::http::HeaderMap {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(axum::http::header::CONTENT_LENGTH, len.to_string().parse().unwrap());
        headers
    }

    // J1：宣言が閾値を超えるときだけ閉じる。閾値 0（未設定）は従来どおり読み捨て
    #[test]
    fn only_large_declared_bodies_close() {
        let threshold = 8 << 20;
        assert_eq!(RejectedTail::of_headers(&with_length(32 << 20), threshold), RejectedTail::Close);
        assert_eq!(RejectedTail::of_headers(&with_length(threshold), threshold), RejectedTail::Drain);
        assert_eq!(RejectedTail::of_headers(&with_length(32 << 20), 0), RejectedTail::Drain);
        assert_eq!(RejectedTail::of_headers(&axum::http::HeaderMap::new(), threshold), RejectedTail::Drain);
    }

    #[test]
    fn only_body_methods_are_big_uploads() {
        use axum::http::Method;
        let big = with_length(32 << 20);
        assert!(is_big_upload(&Method::PUT, &big, 8 << 20));
        assert!(is_big_upload(&Method::POST, &big, 8 << 20));
        assert!(!is_big_upload(&Method::GET, &big, 8 << 20));
        assert!(!is_big_upload(&Method::PUT, &big, 0));
    }

    // J1：閉じる側は上限（1MiB）まで読んだら捨てる（30 秒・32MiB を読み切らない）
    #[tokio::test(start_paused = true)]
    async fn closing_tail_reads_only_the_linger_limit() {
        let polls = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let body = counting_body(64 * 1024, 1000, false, polls.clone(), dropped.clone());
        drain_rejected_tail(body.into_data_stream(), RejectedTail::Close);
        tokio::time::sleep(Duration::from_millis(10)).await;
        tokio::task::yield_now().await;
        assert_eq!(polls.load(Ordering::SeqCst), LINGER_BYTES / (64 * 1024));
        assert!(dropped.load(Ordering::SeqCst), "dropped right after the linger limit");
    }

    // J1：送り続ける相手でも LINGER_TIME で捨てる
    #[tokio::test(start_paused = true)]
    async fn closing_tail_gives_up_after_the_linger_time() {
        let polls = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let body = counting_body(1024, 2, false, polls.clone(), dropped.clone());
        drain_rejected_tail(body.into_data_stream(), RejectedTail::Close);
        tokio::time::sleep(LINGER_TIME + Duration::from_millis(10)).await;
        tokio::task::yield_now().await;
        assert!(dropped.load(Ordering::SeqCst));
    }

    #[tokio::test(start_paused = true)]
    async fn small_tail_is_read_to_the_end() {
        let polls = Arc::new(AtomicUsize::new(0));
        let dropped = Arc::new(AtomicBool::new(false));
        let body = counting_body(1024, 3, true, polls.clone(), dropped.clone());
        drain_rejected_request(profile_put(body, Some(ListenerKind::Proxied)));
        tokio::time::sleep(Duration::from_millis(1)).await;
        tokio::task::yield_now().await;
        assert_eq!(polls.load(Ordering::SeqCst), 4);
        assert!(dropped.load(Ordering::SeqCst), "finished right after the end of the body");
    }
