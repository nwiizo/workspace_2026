    use super::*;
    use chrono::TimeDelta;

    #[test]
    fn synchronized_windows_use_the_remaining_delay() {
        let start = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let starts = [start; 3];
        assert_eq!(stagger_wait("asia", 2500, starts, start), None);
        assert_eq!(
            stagger_wait("europe", 2500, starts, start),
            Some(Duration::from_millis(2500))
        );
        assert_eq!(
            stagger_wait("america", 2500, starts, start + TimeDelta::seconds(2)),
            Some(Duration::from_secs(3))
        );
        assert_eq!(
            stagger_wait("america", 2500, starts, start + TimeDelta::seconds(5)),
            None
        );
        assert_eq!(
            stagger_wait("america", 2500, starts, start + TimeDelta::seconds(6)),
            None
        );
    }

    #[test]
    fn ordinary_windows_and_disabled_stagger_do_not_wait() {
        let start = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let starts = [
            start,
            start + TimeDelta::seconds(3),
            start + TimeDelta::seconds(6),
        ];
        assert_eq!(stagger_wait("america", 2500, starts, start), None);
        assert_eq!(stagger_wait("europe", 0, [start; 3], start), None);
        assert_eq!(stagger_wait("europe", -1, [start; 3], start), None);
        assert_eq!(stagger_wait("unknown", 2500, [start; 3], start), None);
        assert_eq!(stagger_wait("america", i64::MAX, [start; 3], start), None);
    }

    #[test]
    fn near_simultaneous_windows_use_their_own_start() {
        let start = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let starts = [
            start,
            start + TimeDelta::milliseconds(500),
            start + TimeDelta::milliseconds(1500),
        ];
        assert_eq!(
            stagger_wait("america", 2500, starts, start),
            Some(Duration::from_millis(6500))
        );
        let too_far = [starts[0], starts[1], starts[2] + TimeDelta::milliseconds(1)];
        assert_eq!(stagger_wait("america", 2500, too_far, start), None);
        // E860：asia（順 0）が最初に開いても、遅れは最後に開いた地域（+1500ms）から数える
        assert_eq!(
            stagger_wait_for_starts(0, 3500, 300, starts, start),
            Some(Duration::from_millis(5000))
        );
        // 最後に開いたのが自分なら従来と同じ（自分の開始から）
        let asia_last = [start + TimeDelta::milliseconds(1500), start, start + TimeDelta::milliseconds(500)];
        assert_eq!(
            stagger_wait_for_starts(0, 3500, 300, asia_last, start),
            Some(Duration::from_millis(5000))
        );
    }

    #[test]
    fn leading_and_partially_committed_windows_keep_a_bounded_grace() {
        let start = DateTime::from_timestamp(1_800_000_000, 0).unwrap();
        let old = [
            start,
            start - TimeDelta::seconds(12),
            start - TimeDelta::seconds(9),
        ];
        let wait = |starts, now, grace| stagger_wait_for_starts(0, 2500, grace, starts, now);
        assert_eq!(wait(old, start, 300), Some(Duration::from_millis(300)));
        let partial = [old[0], start + TimeDelta::milliseconds(80), old[2]];
        assert_eq!(
            wait(partial, start + TimeDelta::milliseconds(80), 300),
            Some(Duration::from_millis(220))
        );
        // E860：そろったら最後に開いた地域（+160ms）から数える
        let all = [partial[0], partial[1], start + TimeDelta::milliseconds(160)];
        assert_eq!(
            wait(all, start + TimeDelta::milliseconds(160), 300),
            Some(Duration::from_millis(2500))
        );
        assert_eq!(wait(old, start + TimeDelta::milliseconds(300), 300), None);
        assert_eq!(wait(old, start, 0), None);
        assert_eq!(stagger_wait_for_starts(0, 0, 300, old, start), None);
        assert_eq!(
            stagger_wait_for_starts(0, 100, 300, old, start),
            Some(Duration::from_millis(100))
        );
        let ordinary = [
            start,
            start - TimeDelta::seconds(6),
            start - TimeDelta::seconds(3),
        ];
        assert_eq!(wait(ordinary, start, 300), None);
        let later = [start, start + TimeDelta::seconds(3), old[2]];
        assert_eq!(wait(later, start, 300), None);
    }
