    use super::*;

    #[tokio::test]
    async fn runs_jobs_on_fixed_threads() {
        let threads = Threads::spawn(2).unwrap();
        let names = futures_util::future::join_all((0..8).map(|i| {
            threads.run(move || {
                let name = std::thread::current().name().unwrap_or_default().to_owned();
                (i * 2, name)
            })
        }))
        .await;
        for (i, result) in names.into_iter().enumerate() {
            let (value, name) = result.unwrap();
            assert_eq!(value, i * 2);
            assert!(name == "pack-read-0" || name == "pack-read-1", "{name}");
        }
    }

    #[tokio::test]
    async fn dropped_caller_does_not_stop_threads() {
        let threads = Threads::spawn(1).unwrap();
        let (started, wait) = std::sync::mpsc::channel();
        let cancelled = threads.run(move || {
            started.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(20));
        });
        drop(tokio::time::timeout(std::time::Duration::from_millis(1), cancelled).await);
        assert_eq!(threads.run(|| 7).await, Some(7));
        wait.recv().unwrap();
    }
