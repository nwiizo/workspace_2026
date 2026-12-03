    use super::*;

    #[test]
    fn phase_reports_count_mean_and_max_then_resets() {
        let phase = Phase::new("t");
        phase.record(Duration::from_millis(1));
        phase.record(Duration::from_millis(3));
        assert_eq!(phase.take(), (2, 4000, 3000));
        assert_eq!(phase.take(), (0, 0, 0));
    }
