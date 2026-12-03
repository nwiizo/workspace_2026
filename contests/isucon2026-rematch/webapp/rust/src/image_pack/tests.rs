    use super::*;
    use std::os::unix::fs::FileExt;

    // E555：ゼロ埋めしない pread は指定の範囲をそのまま返し、ファイルの終わりを越えたら EOF のエラー
    #[test]
    fn read_exact_uninit_reads_the_range_and_rejects_short_reads() {
        let path = std::env::temp_dir().join(format!("isureal-uninit-{}", std::process::id()));
        let body: Vec<u8> = (0..200_000_u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &body).unwrap();
        let file = File::open(&path).unwrap();
        assert_eq!(read_exact_uninit(&file, 70_000, 12_345).unwrap(), body[12_345..82_345]);
        assert_eq!(read_exact_uninit(&file, 0, 5).unwrap(), Vec::<u8>::new());
        let err = read_exact_uninit(&file, 10, 199_995).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::UnexpectedEof);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn index_roundtrip_sorts_dedupes_and_looks_up() {
        let entries = vec![
            (30_u128, 10_u64, 5_u32),
            (10, 0, 10),
            (20, 15, 1),
            (10, 99, 1),
        ];
        let index = Index::build(entries, 16).unwrap();
        assert_eq!(index.len(), 3);
        assert_eq!(index.lookup(10), Some((0, 10)));
        assert_eq!(index.lookup(20), Some((15, 1)));
        assert_eq!(index.lookup(30), Some((10, 5)));
        assert_eq!(index.lookup(40), None);
        let decoded = Index::decode(&index.encode()).unwrap();
        assert_eq!(decoded.len(), 3);
        assert_eq!(decoded.pack_len, 16);
        assert_eq!(decoded.lookup(20), Some((15, 1)));
        assert_eq!(decoded.entry(2), Some((30, 10, 5)));
    }

    #[test]
    fn index_rejects_entries_beyond_the_pack() {
        assert!(Index::build(vec![(1, 10, 7)], 16).is_err());
        let mut bytes = Index::build(vec![(1, 0, 4)], 4).unwrap().encode();
        bytes.truncate(bytes.len() - 1);
        assert!(Index::decode(&bytes).is_err());
        bytes[0] = b'X';
        assert!(Index::decode(&bytes).is_err());
    }

    #[test]
    fn coalesced_ranges_merge_neighbours_and_split_on_gaps_and_size() {
        // 連続・小さな間隔は 1 回、COALESCE_GAP を超える間隔で区切る
        let sorted = vec![
            (0_u64, 100_u32, 0_usize),
            (100, 50, 1),
            (150 + COALESCE_GAP, 10, 2),
            (150 + 2 * COALESCE_GAP + 11, 10, 3),
        ];
        assert_eq!(coalesced_ranges(&sorted), vec![(0, 3), (3, 4)]);
        // 1 回の読みが COALESCE_MAX を超えるところで区切る
        let big = vec![
            (0_u64, COALESCE_MAX as u32 - 10, 0_usize),
            (COALESCE_MAX - 10, 10, 1),
            (COALESCE_MAX, 10, 2),
        ];
        assert_eq!(coalesced_ranges(&big), vec![(0, 2), (2, 3)]);
        assert!(coalesced_ranges(&[]).is_empty());
    }

    #[test]
    fn pack_reads_bodies_at_recorded_offsets() {
        let dir = std::env::temp_dir().join(format!("isureal-pack-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let pack = dir.join("images.pack");
        std::fs::write(&pack, b"aaaabbbbbbcc").unwrap();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let index = Index::build(vec![(a.as_u128(), 0, 4), (b.as_u128(), 4, 6)], 12).unwrap();
        std::fs::write(index_path(&pack), index.encode()).unwrap();
        let opened = Pack::open(&pack).unwrap();
        let (offset, len) = opened.index().lookup(b.as_u128()).unwrap();
        assert_eq!(opened.read_at(offset, len).unwrap(), b"bbbbbb");
        assert_eq!(canonical_uuid(&a.to_string()), Some(a.as_u128()));
        assert_eq!(canonical_uuid(&a.to_string().to_uppercase()), None);
        // 大きさが違えば開かない（作りかけ・別の pack）
        std::fs::write(&pack, b"aaaabbbbbbccX").unwrap();
        assert!(Pack::open(&pack).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }

    // 延長戦 8：写像から返す本体は pread と同じで、範囲外は作らない。触れて読んだ後はメモリにある
    #[test]
    fn mapped_images_match_pread_and_stay_in_bounds() {
        let dir = std::env::temp_dir().join(format!("isureal-pack-mmap-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("images.pack");
        let page = page();
        let content: Vec<u8> = (0..3 * page + 123).map(|i| (i % 251) as u8).collect();
        std::fs::write(&path, &content).unwrap();
        let file = File::open(&path).unwrap();
        let map = Arc::new(map_file(&file, content.len() as u64).unwrap());
        for (offset, len) in [
            (0u64, 10u32),
            (page as u64 - 5, 4000),
            (2 * page as u64 + 7, 1000),
        ] {
            let image = MappedImage::new(&map, offset, len).unwrap();
            image.touch();
            assert!(image.resident());
            let mut expected = vec![0u8; len as usize];
            file.read_exact_at(&mut expected, offset).unwrap();
            assert_eq!(bytes::Bytes::from_owner(image), expected);
        }
        assert!(MappedImage::new(&map, content.len() as u64 - 3, 4).is_none());
        assert!(MappedImage::new(&map, u64::MAX, 1).is_none());
        drop(map);
        std::fs::remove_dir_all(dir).unwrap();
    }
