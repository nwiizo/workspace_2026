    use super::*;
    use std::fs::OpenOptions;
    use std::io::Write;

    #[tokio::test]
    async fn reserved_log_preserves_records_through_restart_partial_tail_reset_and_disable() {
        use std::os::unix::fs::FileExt;
        let dir = std::env::temp_dir().join(format!("session-reserved-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("sessions.log");
        let record = |i: i64| Record::Login {
            user_id: format!("user-{i}"),
            token_hash: format!("token-{i}"),
            created_at: DateTime::from_timestamp_micros(1_000_000 + i).unwrap(),
        };
        let log = SessionLog::open_with_reserve(path.clone(), Duration::ZERO, 4096).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            4096,
            "reserve before the first record"
        );
        let generation = log.ensure_generation().await.unwrap();
        log.append(&record(1)).await.unwrap();
        let mut expected = vec![Record::Generation(generation.clone()), record(1)];
        let mut seen = Vec::new();
        log.replay(|row| seen.push(row)).unwrap();
        assert_eq!(seen, expected);
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 4096);
        drop(log);

        // A crash can leave a partial, unacknowledged line before the zero tail.
        let contents = std::fs::read(&path).unwrap();
        let end = contents.iter().position(|b| *b == 0).unwrap();
        let file = OpenOptions::new().write(true).open(&path).unwrap();
        file.write_all_at(b"L\tpartial-without-newline", end as u64)
            .unwrap();
        file.sync_data().unwrap();
        let log = SessionLog::open_with_reserve(path.clone(), Duration::ZERO, 4096).unwrap();
        assert_eq!(log.generation(), Some(generation));
        log.append(&record(2)).await.unwrap();
        expected.push(record(2));
        let mut seen = Vec::new();
        log.replay(|row| seen.push(row)).unwrap();
        assert_eq!(
            seen, expected,
            "partial tail cannot eat the next durable record"
        );
        for i in 3..220 {
            log.append(&record(i)).await.unwrap();
            expected.push(record(i));
        }
        let reserved = std::fs::metadata(&path).unwrap().len();
        assert!(reserved > 4096 && reserved.is_multiple_of(4096));
        drop(log);

        let log = SessionLog::open_with_reserve(path.clone(), Duration::ZERO, 4096).unwrap();
        let mut seen = Vec::new();
        log.replay(|row| seen.push(row)).unwrap();
        assert_eq!(
            seen, expected,
            "growth and restart preserve every acknowledged record"
        );
        log.truncate().unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), reserved);
        assert!(log.generation().is_none());
        let next = log.ensure_generation().await.unwrap();
        log.append(&record(999)).await.unwrap();
        expected = vec![Record::Generation(next), record(999)];
        drop(log);

        // Disabling the feature yields an ordinary text log, so a subsequent
        // old binary can append safely after this conversion has been synced.
        let log = SessionLog::open_with_reserve(path.clone(), Duration::ZERO, 0).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        assert!(!bytes.contains(&0));
        let mut seen = Vec::new();
        log.replay(|row| seen.push(row)).unwrap();
        assert_eq!(seen, expected, "reset cannot revive earlier users");
        log.append(&record(1000)).await.unwrap();
        expected.push(record(1000));
        drop(log);
        let log = SessionLog::open_with_reserve(path.clone(), Duration::ZERO, 4096).unwrap();
        let mut seen = Vec::new();
        log.replay(|row| seen.push(row)).unwrap();
        assert_eq!(seen, expected, "enabling again preserves the text log");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn records_round_trip_and_partial_lines_are_ignored() {
        let login = Record::Login {
            user_id: "u1".to_owned(),
            token_hash: "ab".to_owned(),
            created_at: DateTime::from_timestamp_micros(1_794_000_000_123_456).unwrap(),
        };
        let logout = Record::Logout {
            user_id: "u1".to_owned(),
            token_hash: "ab".to_owned(),
        };
        let authority = Record::Authority {
            user_id: "u1".to_owned(),
            region: "europe".to_owned(),
        };
        for record in [&login, &logout, &authority] {
            let line = record.encode();
            assert_eq!(Record::decode(line.as_bytes()).as_ref(), Some(record));
            // 改行の無い書きかけの行は使わない
            assert_eq!(Record::decode(line.trim_end().as_bytes()), None);
        }
        assert_eq!(Record::decode(b"L\tu1\tab\n"), None);
        assert_eq!(Record::decode(b"X\tu1\tab\n"), None);
        assert_eq!(Record::decode(b"A\tu1\tunknown\n"), None);
    }

    #[tokio::test]
    async fn pending_waits_for_its_sequence_and_propagates_sync_failure() {
        let dir = std::env::temp_dir().join(format!("session-pending-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        let path = dir.join("sessions.log");
        let (file, _) = LogFile::open(&path, 4096).unwrap();
        // Drive the sync result explicitly so a fast filesystem cannot hide an
        // early acknowledgement or make the failure boundary nondeterministic.
        let (sender, synced) = watch::channel(Synced {
            seq: 0,
            failed: false,
        });
        let log = SessionLog {
            path,
            shared: Arc::new(Shared {
                pending: Mutex::new(Pending {
                    file,
                    written: 0,
                    generation: None,
                    generation_seq: 0,
                }),
                wake: Condvar::new(),
            }),
            synced,
        };
        let record = Record::Logout {
            user_id: "alice".to_owned(),
            token_hash: "token".to_owned(),
        };
        let mut first = Box::pin(log.append_pending(&record).unwrap().wait());
        let mut second = Box::pin(log.append_pending(&record).unwrap().wait());
        assert!(futures_util::poll!(first.as_mut()).is_pending());
        assert!(futures_util::poll!(second.as_mut()).is_pending());
        log.shared
            .pending
            .lock()
            .unwrap()
            .file
            .file
            .sync_data()
            .unwrap();
        sender.send_replace(Synced {
            seq: 1,
            failed: false,
        });
        first.await.unwrap();
        assert!(futures_util::poll!(second.as_mut()).is_pending());
        sender.send_replace(Synced {
            seq: 1,
            failed: true,
        });
        assert!(
            second.await.is_err(),
            "unconfirmed sequence must never return success"
        );
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn append_replay_and_truncate() {
        let dir = std::env::temp_dir().join(format!("session-log-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = SessionLog::open(dir.join("sessions.log"), Duration::from_micros(200)).unwrap();
        let login = Record::Login {
            user_id: "u1".to_owned(),
            token_hash: "t1".to_owned(),
            created_at: DateTime::from_timestamp_micros(1_000_000).unwrap(),
        };
        let logout = Record::Logout {
            user_id: "u1".to_owned(),
            token_hash: "t1".to_owned(),
        };
        log.append(&login).await.unwrap();
        log.append(&logout).await.unwrap();
        let mut seen = Vec::new();
        assert_eq!(log.replay(|r| seen.push(r)).unwrap(), 2);
        assert_eq!(seen, vec![login.clone(), logout]);
        log.truncate().unwrap();
        assert_eq!(log.replay(|_| ()).unwrap(), 0);
        // 空にした後も追記できる（append モードなので末尾＝先頭から）
        log.append(&login).await.unwrap();
        let mut seen = Vec::new();
        log.replay(|r| seen.push(r)).unwrap();
        assert_eq!(seen, vec![login]);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn generation_survives_restart_and_partial_tail_does_not_eat_next_commit() {
        let dir = std::env::temp_dir().join(format!("session-generation-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sessions.log");
        let log = SessionLog::open(path.clone(), Duration::ZERO).unwrap();
        let generation = log.ensure_generation().await.unwrap();
        drop(log);
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"L\tuncommitted")
            .unwrap();
        let restarted = SessionLog::open(path.clone(), Duration::ZERO).unwrap();
        assert_eq!(restarted.ensure_generation().await.unwrap(), generation);
        let record = Record::Logout {
            user_id: "alice".to_owned(),
            token_hash: "token".to_owned(),
        };
        restarted.append(&record).await.unwrap();
        drop(restarted);
        let restarted = SessionLog::open(path, Duration::ZERO).unwrap();
        let mut seen = Vec::new();
        restarted.replay(|record| seen.push(record)).unwrap();
        assert_eq!(seen, vec![Record::Generation(generation.clone()), record]);
        restarted.truncate().unwrap();
        assert!(restarted.generation().is_none());
        assert_ne!(restarted.ensure_generation().await.unwrap(), generation);
        std::fs::remove_dir_all(dir).unwrap();
    }
