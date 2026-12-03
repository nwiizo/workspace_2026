    use super::*;

    // E532：初動の割合は、期間を門が初めて見てから決めた時間の間に割り当てる枠だけ。設定が無ければ使わない
    // E543：「まもなく届く」の数は 0 より下がらない
    #[test]
    fn saturating_decrement_stops_at_zero() {
        let counter = std::sync::atomic::AtomicUsize::new(1);
        saturating_decrement(&counter);
        saturating_decrement(&counter);
        assert_eq!(counter.load(std::sync::atomic::Ordering::Relaxed), 0);
    }

    // E536：欧米の待受の投稿だけを別にも数え、終われば戻す（asia の門が道を譲る判定に使う）
    #[test]
    fn edge_posts_are_counted_separately() {
        let before = EDGE_POSTS_IN_FLIGHT.load(std::sync::atomic::Ordering::Relaxed);
        let asia = PostInFlight::start("asia");
        assert_eq!(
            EDGE_POSTS_IN_FLIGHT.load(std::sync::atomic::Ordering::Relaxed),
            before
        );
        let europe = PostInFlight::start("europe");
        let america = PostInFlight::start("america");
        assert_eq!(
            EDGE_POSTS_IN_FLIGHT.load(std::sync::atomic::Ordering::Relaxed),
            before + 2
        );
        assert!(!edge_has_room(before + 2));
        assert!(edge_has_room(before + 3));
        drop(europe);
        drop(america);
        drop(asia);
        assert_eq!(
            EDGE_POSTS_IN_FLIGHT.load(std::sync::atomic::Ordering::Relaxed),
            before
        );
    }

    #[test]
    fn early_interval_applies_only_inside_the_early_window() {
        let opened = Instant::now();
        let early = Some(Duration::from_millis(2));
        let window = Duration::from_millis(3000);
        assert_eq!(early_interval_with(window, early, opened, opened), early);
        assert_eq!(
            early_interval_with(window, early, opened + Duration::from_millis(2999), opened),
            early
        );
        assert_eq!(
            early_interval_with(window, early, opened + Duration::from_millis(3000), opened),
            None
        );
        assert_eq!(early_interval_with(window, None, opened, opened), None);
        assert_eq!(
            early_interval_with(Duration::ZERO, early, opened, opened),
            None
        );
    }
