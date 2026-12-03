    use super::*;

    fn fixture() -> (std::path::PathBuf, File, Vec<u8>) {
        let path = std::env::temp_dir().join(format!("isureal-read-pool-{}", uuid::Uuid::new_v4()));
        let data: Vec<u8> = (0..700_000).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &data).unwrap();
        let file = File::open(&path).unwrap();
        (path, file, data)
    }

    #[test]
    fn response_clones_keep_the_buffer_until_the_last_reference_is_gone() {
        let (path, file, content) = fixture();
        let pool = Arc::new(ReadPool::new(2 * MIN_CAPACITY, MAX_CAPACITY));
        let first = pool.read(&file, 3000, 100).unwrap();
        let ptr = first.as_ptr();
        let tail = first.slice(100..);
        drop(first);
        assert_eq!(pool.idle.lock().unwrap().bytes, 0);
        let second = pool.read(&file, 2000, 6000).unwrap();
        assert_ne!(ptr, second.as_ptr());
        assert_eq!(&tail[..], &content[200..3100]);
        assert_eq!(&second[..], &content[6000..8000]);
        drop(second);
        drop(tail);
        assert_eq!(pool.idle.lock().unwrap().bytes, 2 * MIN_CAPACITY);
        let shorter = pool.read(&file, 17, 20000).unwrap();
        assert_eq!(shorter.as_ptr(), ptr, "reuse the last returned buffer");
        assert_eq!(
            &shorter[..],
            &content[20000..20017],
            "no previous-image tail"
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn idle_capacity_is_bounded_and_large_reads_bypass_the_pool() {
        let (path, file, content) = fixture();
        let pool = Arc::new(ReadPool::new(2 * MIN_CAPACITY, MAX_CAPACITY));
        let pending: Vec<_> = (0..8)
            .map(|i| pool.read(&file, 3000, i * 4000).unwrap())
            .collect();
        drop(pending);
        assert_eq!(pool.idle.lock().unwrap().bytes, 2 * MIN_CAPACITY);
        for len in [0, 16_000, MAX_CAPACITY + 1] {
            assert_eq!(&pool.read(&file, len, 0).unwrap()[..], &content[..len]);
            assert_eq!(pool.idle.lock().unwrap().bytes, 2 * MIN_CAPACITY);
        }
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn partial_read_failure_returns_capacity_without_exposing_partial_data() {
        let (path, file, content) = fixture();
        let pool = Arc::new(ReadPool::new(MIN_CAPACITY, MAX_CAPACITY));
        let error = pool
            .read(&file, 3000, content.len() as u64 - 10)
            .unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
        assert_eq!(pool.idle.lock().unwrap().bytes, MIN_CAPACITY);
        assert_eq!(
            &pool.read(&file, 1500, 123).unwrap()[..],
            &content[123..1623]
        );
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    #[ignore = "isolated process: test IMAGE_PACK path, EXPORT_POOL_MB=2, POOL_MB=4"]
    async fn export_ranges_keep_order_clones_and_separate_bounded_capacity() {
        let path = std::path::PathBuf::from(std::env::var_os("ISUREAL_IMAGE_PACK").unwrap());
        assert!(
            path.parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("isureal-export-pool-test-")
        );
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let content: Vec<u8> = (0..1_100_000).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &content).unwrap();
        let ranges = [
            (1, 0, 200_000),
            (2, 300_000, 350_000),
            (3, 800_000, 300_000),
        ];
        let index = super::super::Index::build(ranges.to_vec(), content.len() as u64).unwrap();
        std::fs::write(super::super::index_path(&path), index.encode()).unwrap();
        let ids: Vec<String> = [3, 1, 99, 2, 1]
            .into_iter()
            .map(|id| uuid::Uuid::from_u128(id).to_string())
            .collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        let pool = configured_export().unwrap();
        let get_pool = configured().unwrap();
        assert_eq!(pool.limit, 2 * 1024 * 1024);
        assert_eq!(get_pool.max_read, MAX_CAPACITY);
        assert!(!Arc::ptr_eq(pool, get_pool));
        let first = super::super::read_many(&ids).await;
        assert_eq!(
            &first[0].as_ref().unwrap()[..],
            &content[800_000..1_100_000]
        );
        assert_eq!(&first[1].as_ref().unwrap()[..], &content[..200_000]);
        assert!(first[2].is_none());
        assert_eq!(&first[3].as_ref().unwrap()[..], &content[300_000..650_000]);
        assert_eq!(first[1], first[4]);
        let held = first[1].as_ref().unwrap().slice(100..);
        drop(first);
        assert_eq!(
            pool.idle.lock().unwrap().bytes,
            512 * 1024,
            "the coalesced 1MiB range is still held by a slice"
        );
        let second = super::super::read_many(&ids).await;
        let pointer = second[1].as_ref().unwrap().as_ptr();
        assert_ne!(held.as_ptr(), pointer.wrapping_add(100));
        assert_eq!(&held[..], &content[100..200_000]);
        drop(second);
        drop(held);
        assert!(pool.idle.lock().unwrap().bytes <= pool.limit);
        let third = super::super::read_many(&ids).await;
        assert_eq!(third[1].as_ref().unwrap().as_ptr(), pointer);
        drop(third);
        assert_eq!(get_pool.idle.lock().unwrap().bytes, 0);
        // Immutable production packs cannot truncate; model a failed pread to
        // check that no range from the partial batch is exposed to export.
        std::fs::write(&path, [0u8; 10]).unwrap();
        assert!(
            super::super::read_many(&ids)
                .await
                .iter()
                .all(Option::is_none)
        );
        assert!(pool.idle.lock().unwrap().bytes <= pool.limit);
        std::fs::remove_file(super::super::index_path(&path)).unwrap();
        std::fs::remove_file(path).unwrap();
    }

    // 常駐ファイルでの追加費用を比較する。本番のmimalloc・多数の送信中応答による
    // ページの返却/再確保はこの試験では再現しないので、得点の代わりには使わない。
    #[test]
    #[ignore = "manual release comparison of pread and bounded buffer reuse"]
    fn compare_resident_pread_with_buffer_reuse() {
        let (path, file, content) = fixture();
        let pool = Arc::new(ReadPool::new(32 * 1024 * 1024, MAX_CAPACITY));
        const LEN: usize = 44 * 1024;
        const READS: usize = 10_000;
        let run = |reuse| {
            let started = std::time::Instant::now();
            for i in 0..READS {
                let offset = (i * 997 % (content.len() - LEN)) as u64;
                let data = if reuse {
                    pool.read(&file, LEN, offset).unwrap()
                } else {
                    Bytes::from(super::super::read_exact_uninit(&file, LEN, offset).unwrap())
                };
                std::hint::black_box(data);
            }
            started.elapsed().as_nanos() as u64 / READS as u64
        };
        // ファイルのページと両方の経路を温め、順番を交互にして7組比べる。
        run(false);
        run(true);
        let mut legacy = Vec::new();
        let mut pooled = Vec::new();
        for pair in 0..7 {
            let (a, b) = if pair % 2 == 0 {
                (run(false), run(true))
            } else {
                let b = run(true);
                (run(false), b)
            };
            eprintln!("pread pair={pair} legacy_ns={a} pooled_ns={b}");
            legacy.push(a);
            pooled.push(b);
        }
        legacy.sort_unstable();
        pooled.sort_unstable();
        eprintln!(
            "pread median legacy_ns={} pooled_ns={}",
            legacy[3], pooled[3]
        );
        std::fs::remove_file(path).unwrap();
    }
