    use super::*;

    // E527：背景の読み直しの印は、正常に終わっても panic で中断しても drop で戻る
    #[test]
    fn reloading_flag_is_cleared_on_drop_and_panic() {
        let flag = std::sync::atomic::AtomicBool::new(true);
        drop(ReloadingFlag(&flag));
        assert!(!flag.load(std::sync::atomic::Ordering::Acquire));
        flag.store(true, std::sync::atomic::Ordering::Release);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = ReloadingFlag(&flag);
            panic!("reload failed");
        }));
        assert!(result.is_err());
        assert!(!flag.load(std::sync::atomic::Ordering::Acquire));
    }
