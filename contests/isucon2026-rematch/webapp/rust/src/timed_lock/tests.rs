    use super::*;
    use crate::phase::{STATE_READ_WAIT as READ_WAIT, STATE_WRITE_WAIT as WRITE_WAIT};
    use std::sync::Arc;

    #[test]
    fn holds_are_summed_per_call_site_and_listed_by_total() {
        let short = Location::caller();
        let long = Location::caller();
        let mut holds = HashMap::new();
        add_hold(&mut holds, (false, short), Duration::from_micros(1_500));
        add_hold(&mut holds, (true, long), Duration::from_micros(4_000));
        add_hold(&mut holds, (true, long), Duration::from_micros(8_000));
        let line = format_holds(holds).unwrap();
        let write = format!("w@{}:{}=2/6.0/8.0", long.file(), long.line());
        let read = format!("r@{}:{}=1/1.5/1.5", short.file(), short.line());
        assert!(line.starts_with("lock_hold "), "{line}");
        let (w, r) = (line.find(&write).unwrap(), line.find(&read).unwrap());
        assert!(w < r, "larger total first: {line}");
        assert_eq!(format_holds(HashMap::new()), None);
    }

    #[test]
    fn std_lock_keeps_values_and_waits_for_the_writer() {
        let lock = Arc::new(TimedRwLock::new(1, &READ_WAIT, &WRITE_WAIT));
        assert_eq!(*lock.read().unwrap(), 1);
        *lock.write().unwrap() += 1;
        let guard = lock.write().unwrap();
        let reader = {
            let lock = Arc::clone(&lock);
            std::thread::spawn(move || *lock.read().unwrap())
        };
        std::thread::sleep(Duration::from_millis(20));
        drop(guard);
        assert_eq!(reader.join().unwrap(), 2);
    }

    #[tokio::test]
    async fn async_lock_keeps_values_and_waits_for_the_writer() {
        let lock = Arc::new(TimedAsyncRwLock::new(1, &READ_WAIT, &WRITE_WAIT));
        assert_eq!(*lock.read().await, 1);
        *lock.write().await += 1;
        let guard = lock.write().await;
        let reader = {
            let lock = Arc::clone(&lock);
            tokio::spawn(async move { *lock.read().await })
        };
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(guard);
        assert_eq!(reader.await.unwrap(), 2);
    }
