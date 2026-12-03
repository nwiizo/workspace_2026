    use super::*;
    use std::path::PathBuf;

    const MAX: usize = 32 * 1024 * 1024;

    struct Directory(PathBuf);
    impl Directory {
        fn new() -> Self {
            Self(std::env::temp_dir().join(format!("isureal-append-{}", Uuid::new_v4())))
        }
        fn file(&self) -> PathBuf {
            self.0.join(FILE_NAME)
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn body(n: usize, seed: u8) -> Bytes {
        Bytes::from(
            (0..n)
                .map(|i| (i as u8).wrapping_mul(31) ^ seed)
                .collect::<Vec<_>>(),
        )
    }

    #[tokio::test]
    async fn put_get_reopen_and_idempotent_retry() {
        let directory = Directory::new();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        {
            let store = AppendStore::open(&directory.0, MAX).unwrap();
            store.put(a, body(1000, 1)).await.unwrap();
            store.put(b, body(0, 2)).await.unwrap();
            // 同じ本体の再試行は追記しない。違う本体は拒否する
            let size = std::fs::metadata(directory.file()).unwrap().len();
            store.put(a, body(1000, 1)).await.unwrap();
            assert_eq!(std::fs::metadata(directory.file()).unwrap().len(), size);
            assert!(store.put(a, body(1000, 9)).await.is_err());
            assert_eq!(store.get(&a).unwrap().unwrap(), body(1000, 1));
            assert_eq!(store.get(&Uuid::new_v4()).unwrap(), None);
        }
        let store = AppendStore::open(&directory.0, MAX).unwrap();
        assert_eq!(store.get(&a).unwrap().unwrap(), body(1000, 1));
        assert_eq!(store.get(&b).unwrap().unwrap(), body(0, 2));
        store.put(a, body(1000, 1)).await.unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(directory.file())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    // 旧形式の個別ファイルに同じ ID があれば、同じ本体は追記せず成功、違う本体は拒否して内容を変えない
    #[tokio::test]
    async fn legacy_file_with_same_id_is_immutable() {
        let directory = Directory::new();
        std::fs::create_dir_all(&directory.0).unwrap();
        let id = Uuid::new_v4();
        let legacy = directory.0.join(id.to_string());
        std::fs::write(&legacy, body(300, 1)).unwrap();
        let store = AppendStore::open(&directory.0, MAX).unwrap();
        store.put(id, body(300, 1)).await.unwrap();
        assert_eq!(std::fs::metadata(directory.file()).unwrap().len(), 0);
        assert!(store.put(id, body(300, 2)).await.is_err());
        assert_eq!(std::fs::metadata(directory.file()).unwrap().len(), 0);
        assert_eq!(store.get(&id).unwrap(), None);
        assert_eq!(std::fs::read(&legacy).unwrap(), body(300, 1));
    }

    #[tokio::test]
    async fn reopen_truncates_partial_and_corrupt_tail() {
        let directory = Directory::new();
        let (a, b) = (Uuid::new_v4(), Uuid::new_v4());
        let valid_end;
        {
            let store = AppendStore::open(&directory.0, MAX).unwrap();
            store.put(a, body(5000, 3)).await.unwrap();
            valid_end = std::fs::metadata(directory.file()).unwrap().len();
            store.put(b, body(5000, 4)).await.unwrap();
        }
        // b の本体を壊す（ヘッダは正しいが中身が書きかけ）
        let file = OpenOptions::new()
            .write(true)
            .open(directory.file())
            .unwrap();
        file.write_all_at(&[0xff; 64], valid_end + HDR as u64 + 100)
            .unwrap();
        drop(file);
        {
            let store = AppendStore::open(&directory.0, MAX).unwrap();
            assert_eq!(
                std::fs::metadata(directory.file()).unwrap().len(),
                valid_end
            );
            assert_eq!(store.get(&a).unwrap().unwrap(), body(5000, 3));
            assert_eq!(store.get(&b).unwrap(), None);
            // 切り詰めた後の追記と読み出し
            store.put(b, body(5000, 4)).await.unwrap();
            assert_eq!(store.get(&b).unwrap().unwrap(), body(5000, 4));
        }
        // ヘッダの途中で切れた末尾・長さが末尾を越える記録
        let size = std::fs::metadata(directory.file()).unwrap().len();
        let file = OpenOptions::new()
            .write(true)
            .open(directory.file())
            .unwrap();
        let mut torn = header(&Uuid::new_v4(), &body(9000, 5)).to_vec();
        torn.extend_from_slice(&body(100, 5));
        file.write_all_at(&torn, size).unwrap();
        drop(file);
        let store = AppendStore::open(&directory.0, MAX).unwrap();
        assert_eq!(std::fs::metadata(directory.file()).unwrap().len(), size);
        assert_eq!(store.get(&b).unwrap().unwrap(), body(5000, 4));
        std::fs::OpenOptions::new()
            .write(true)
            .open(directory.file())
            .unwrap()
            .write_all_at(&MAGIC[..], size)
            .unwrap();
        drop(store);
        let _store = AppendStore::open(&directory.0, MAX).unwrap();
        assert_eq!(std::fs::metadata(directory.file()).unwrap().len(), size);
    }

    #[tokio::test]
    async fn sync_failure_fails_waiters_and_disables_store() {
        let directory = Directory::new();
        let store = AppendStore::open(&directory.0, MAX).unwrap();
        let before = Uuid::new_v4();
        store.put(before, body(10, 6)).await.unwrap();
        store.fail_next_sync.store(true, Ordering::SeqCst);
        let failed = Uuid::new_v4();
        assert!(store.put(failed, body(10, 7)).await.is_err());
        // 以後の追記も、同じ ID の再試行も、成功を返さない
        assert!(store.put(Uuid::new_v4(), body(10, 8)).await.is_err());
        assert!(store.put(failed, body(10, 7)).await.is_err());
        assert!(store.status().3);
        assert!(store.collect(&HashSet::new()).is_err());
        // 同期済みだった記録は読める
        assert_eq!(store.get(&before).unwrap().unwrap(), body(10, 6));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_puts_share_syncs() {
        let directory = Directory::new();
        let store = AppendStore::open(&directory.0, MAX).unwrap();
        let ids: Vec<Uuid> = (0..64).map(|_| Uuid::new_v4()).collect();
        let tasks: Vec<_> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| {
                let store = Arc::clone(&store);
                let id = *id;
                tokio::spawn(async move { store.put(id, body(20_000, i as u8)).await })
            })
            .collect();
        for task in tasks {
            task.await.unwrap().unwrap();
        }
        for (i, id) in ids.iter().enumerate() {
            assert_eq!(store.get(id).unwrap().unwrap(), body(20_000, i as u8));
            assert!(store.contains(id));
        }
        assert!(!store.contains(&Uuid::new_v4()));
        let (count, end, syncs, failed) = store.status();
        assert_eq!(count, 64);
        assert!(!failed);
        assert!(syncs <= 64, "syncs={syncs}");
        // E110：同期の実測は全記録を数え、追記した bytes は末尾の位置と一致する
        assert_eq!(store.sync_records.load(Ordering::Relaxed), 64);
        assert!(store.sync_total_us.load(Ordering::Relaxed) > 0);
        assert_eq!(store.written_bytes.load(Ordering::Relaxed), end);
        eprintln!("64 puts used {syncs} data syncs");
        // writer ロックの下で順に書かれているので、再起動後も全記録が読める
        drop(store);
        let store = AppendStore::open(&directory.0, MAX).unwrap();
        for (i, id) in ids.iter().enumerate() {
            assert_eq!(store.get(id).unwrap().unwrap(), body(20_000, i as u8));
        }
    }

    #[tokio::test]
    async fn collect_truncates_only_without_live_records() {
        let directory = Directory::new();
        let store = AppendStore::open(&directory.0, MAX).unwrap();
        let (live, orphan) = (Uuid::new_v4(), Uuid::new_v4());
        store.put(live, body(100, 1)).await.unwrap();
        store.put(orphan, body(100, 2)).await.unwrap();
        assert_eq!(
            store.collect(&HashSet::from([live.to_string()])).unwrap(),
            (1, false)
        );
        assert_eq!(store.get(&live).unwrap().unwrap(), body(100, 1));
        assert_eq!(store.collect(&HashSet::new()).unwrap(), (0, true));
        assert_eq!(std::fs::metadata(directory.file()).unwrap().len(), 0);
        assert_eq!(store.get(&live).unwrap(), None);
        store.put(live, body(100, 3)).await.unwrap();
        drop(store);
        let store = AppendStore::open(&directory.0, MAX).unwrap();
        assert_eq!(store.get(&live).unwrap().unwrap(), body(100, 3));
    }
