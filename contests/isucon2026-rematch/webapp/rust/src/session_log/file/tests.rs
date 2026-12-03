    use super::*;

    fn path() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("session-file-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir(&dir).unwrap();
        dir.join("sessions.log")
    }

    #[test]
    fn interrupted_reset_and_failed_write_cannot_revive_tail_records() {
        let path = path();
        let (mut log, _) = LogFile::open(&path, 4096).unwrap();
        let old = Record::Logout {
            user_id: "old".repeat(64),
            token_hash: "old-token".to_owned(),
        }
        .encode();
        log.append(old.as_bytes()).unwrap();
        log.append(old.as_bytes()).unwrap();
        log.file.sync_data().unwrap();
        // Simulate a reset interrupted before the entire written prefix is zero.
        log.file.write_all_at(&[0; 64], 0).unwrap();
        log.file.sync_data().unwrap();
        drop(log);
        let (mut log, _) = LogFile::open(&path, 4096).unwrap();
        assert_eq!(log.end, 0);
        let row = b"O\tnew\ttoken\n";
        for _ in 0..30 {
            log.append(row).unwrap();
        }
        log.file.sync_data().unwrap();
        drop(log);
        let (mut log, _) = LogFile::open(&path, 4096).unwrap();
        assert_eq!(log.end, (30 * row.len()) as u64);
        let contents = std::fs::read(&path).unwrap();
        assert!(contents[log.end as usize..].iter().all(|b| *b == 0));

        // A failed write poisons append until reset/reopen; no later successful
        // response can acknowledge a row joined onto an unknown partial tail.
        let writable = log.file.try_clone().unwrap();
        log.file = File::open(&path).unwrap();
        assert!(log.append(old.as_bytes()).is_err());
        log.file = writable;
        assert!(log.append(row).is_err());
        assert!(log.dirty_end > log.end);
        log.reset().unwrap();
        assert_eq!(log.file.metadata().unwrap().len(), 4096);
        log.append(row).unwrap();
        log.file.sync_data().unwrap();
        drop(log);
        let (log, _) = LogFile::open(&path, 0).unwrap();
        assert_eq!(log.end, row.len() as u64);
        assert_eq!(std::fs::read(&path).unwrap(), row);
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
    }

    #[test]
    #[ignore = "filesystem timing; run on an isolated Linux ext4 volume"]
    fn measure_reserved_log_io_and_initialize() {
        use std::time::Instant;
        let row = Record::Logout {
            user_id: "u".repeat(64),
            token_hash: "t".repeat(64),
        }
        .encode();
        for reserve in [0, 16 * 1024 * 1024, 256 * 1024 * 1024] {
            let path = path();
            let started = Instant::now();
            let (mut log, _) = LogFile::open(&path, reserve).unwrap();
            let open_ms = started.elapsed().as_secs_f64() * 1000.0;
            let mut times = Vec::new();
            for _ in 0..1000 {
                let started = Instant::now();
                log.append(row.as_bytes()).unwrap();
                log.file.sync_data().unwrap();
                times.push(started.elapsed().as_nanos());
            }
            times.sort_unstable();
            for _ in 0..62_000 {
                log.append(row.as_bytes()).unwrap();
            }
            log.file.sync_data().unwrap();
            let written = log.end;
            let capacity = log.file.metadata().unwrap().len();
            let started = Instant::now();
            log.reset().unwrap();
            let reset_ms = started.elapsed().as_secs_f64() * 1000.0;
            assert_eq!(log.end, 0);
            if reserve != 0 {
                assert_eq!(log.file.metadata().unwrap().len(), capacity);
            }
            drop(log);
            let (log, _) = LogFile::open(&path, reserve).unwrap();
            assert_eq!(log.end, 0, "reset persists after reopen");
            eprintln!(
                "session_log_io reserve={reserve} capacity={capacity} written={written} open_ms={open_ms:.3} append_sync_p50_us={:.3} append_sync_p99_us={:.3} reset_ms={reset_ms:.3}",
                times[500] as f64 / 1000.0,
                times[990] as f64 / 1000.0
            );
            std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        }
    }
