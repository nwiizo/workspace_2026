    #[test]
    fn buckets_split_at_limits() {
        assert_eq!(super::bucket(1), 0);
        assert_eq!(super::bucket(64), 0);
        assert_eq!(super::bucket(65), 1);
        assert_eq!(super::bucket(1 << 20), 7);
        assert_eq!(super::bucket((1 << 20) + 1), 8);
    }

    #[test]
    fn peak_keeps_transient_high_until_read() {
        use super::{Ordering, PEAK, TOTAL, add};
        let base = TOTAL.0.load(Ordering::Relaxed);
        PEAK.0.store(base, Ordering::Relaxed);
        add(1 << 30, 1 << 30);
        add(1 << 30, -(1 << 30));
        assert!(PEAK.0.load(Ordering::Relaxed) >= base + (1 << 30));
    }
