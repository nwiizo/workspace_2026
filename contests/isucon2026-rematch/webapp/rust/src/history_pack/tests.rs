    use super::*;

    pub(super) fn sample() -> HistoryPack {
        let mut builder = Builder::default();
        let public = builder.symbol("public").unwrap();
        let none = builder.symbol("none").unwrap();
        let like = builder.symbol("like").unwrap();
        let caption = builder.string(Some("こんにちは")).unwrap();
        let body = builder.string(Some("comment")).unwrap();
        let locality = builder.string(None).unwrap();
        let pack = builder.pack_mut();
        let day = |d: u32| date_days(NaiveDate::from_ymd_opt(2026, 2, d).unwrap());
        let post = |id: u128, at: i64, date: i32| PostRecord {
            id,
            window: 9,
            image: id + 100,
            posted_at: at,
            on_time_deadline: at,
            date,
            visibility: public,
            location_kind: none,
            latitude: f64::NAN,
            longitude: 1.5,
            locality,
            caption,
            realmojis: Span::default(),
            comments: Span::default(),
        };
        pack.posts = vec![
            post(1, 100, day(1)),
            post(2, 300, day(2)),
            post(3, 300, day(2)),
            post(4, 400, day(3)),
        ];
        pack.posts[3].realmojis = Span { start: 0, len: 1 };
        pack.posts[3].comments = Span { start: 0, len: 1 };
        pack.realmojis = vec![RealmojiRecord {
            id: 50,
            image: 51,
            reactor: 7,
            created_at: 500,
            reaction_type: like,
        }];
        pack.comments = vec![CommentRecord {
            id: 60,
            author: 7,
            created_at: 600,
            body,
        }];
        pack.authors = vec![AuthorRecord {
            author: 42,
            posts: Span { start: 0, len: 4 },
        }];
        builder.finish()
    }

    #[tokio::test]
    async fn m1_history_pack_matches_owner_after_snapshot_and_user_changes() {
        use crate::replica::{Batch, Cursor};
        use crate::state::replication::{Change, empty_snapshot_for_test, replica_state_for_test, session_snapshot_for_test};
        let owner = replica_state_for_test();
        let replica = replica_state_for_test();
        let cursor = |seq| Cursor { epoch: "m1-pack".to_owned(), seq };
        owner.apply_replication(&Cursor::default(), Batch {
            cursor: cursor(0), from: 0, snapshot: Some(empty_snapshot_for_test()), changes: vec![],
            filtered: false, as_of_micros: None, synchronous_writes: false, synchronous_user_auth: false, blob_gc_nonce: None,
        }).unwrap();
        let changes = [42, 7].into_iter().enumerate().map(|(i, id)| (i as u64 + 1, Change::User {
            id: uuid_text(id), user: Some(User {
                id: uuid_text(id), username: format!("user-{id}"), display_name: format!("表示名{id}"),
                region: "asia".to_owned(), status: "active".to_owned(), secret_key_hash: "00".repeat(32), ..Default::default()
            }),
        })).collect();
        owner.apply_replication(&cursor(0), Batch {
            cursor: cursor(2), from: 0, snapshot: None, changes,
            filtered: true, as_of_micros: None, synchronous_writes: false, synchronous_user_auth: false, blob_gc_nonce: None,
        }).unwrap();
        // Restore the wire snapshot into the second state, as on replica startup.
        let snapshot = serde_json::from_slice(&serde_json::to_vec(&session_snapshot_for_test(&owner, None)).unwrap()).unwrap();
        replica.apply_replication(&Cursor::default(), Batch {
            cursor: cursor(2), from: 2, snapshot: Some(snapshot), changes: vec![],
            filtered: true, as_of_micros: None, synchronous_writes: false, synchronous_user_auth: false, blob_gc_nonce: None,
        }).unwrap();
        let path = write_temp(&sample());
        let loaded = Loaded::new(HistoryPack::read_mapped(&path).unwrap());
        let mapped_records = Loaded::read_mapped_records(&path).unwrap();
        let start = NaiveDate::from_ymd_opt(2026, 2, 1).unwrap();
        let end = NaiveDate::from_ymd_opt(2026, 3, 1).unwrap();
        let render = |state| memories_from(&loaded, state, &uuid_text(42), start, end, None, "").unwrap();
        let original = render(&owner);
        let render_mapped = |state| memories_from(&mapped_records, state, &uuid_text(42), start, end, None, "").unwrap();
        assert_eq!(serde_json::to_value(&original).unwrap(), serde_json::to_value(render_mapped(&owner)).unwrap());
        assert_eq!(original.items.len(), 4);
        assert_eq!(original.items[0].comments.len(), 1);
        assert_eq!(original.items[0].realmojis.len(), 1);
        assert_eq!(serde_json::to_value(&original).unwrap(), serde_json::to_value(render(&replica)).unwrap());
        // Current user changes, including deletion, must affect both renderers.
        for state in [&owner, &replica] {
            state.apply_replication(&cursor(2), Batch {
                cursor: cursor(3), from: 2, snapshot: None,
                changes: vec![(3, Change::User { id: uuid_text(7), user: None })],
                filtered: true, as_of_micros: None, synchronous_writes: false, synchronous_user_auth: false, blob_gc_nonce: None,
            }).unwrap();
        }
        let changed = render(&replica);
        assert_eq!(serde_json::to_value(&changed).unwrap(), serde_json::to_value(render_mapped(&replica)).unwrap());
        assert!(changed.items[0].comments.is_empty());
        assert!(changed.items[0].realmojis.is_empty());
        assert_eq!(serde_json::to_value(render(&owner)).unwrap(), serde_json::to_value(changed).unwrap());
        std::fs::remove_file(path).unwrap();
    }

    // 依頼 M′（欧米の受け口に history pack）：受け口の複製は history の stream（Counts・Date・Post）だけで、走行中に投稿した
    // 作者の走行の日付に掛かる月と、走行中に消えた投稿を含む頁を pack で返さない（None＝従来の SQL か持ち主への中継）
    #[tokio::test]
    async fn edge_replica_pack_falls_back_for_run_authors_and_gone_posts() {
        use crate::replica::{Batch, Cursor};
        use crate::state::replication::{Change, empty_snapshot_for_test, replica_state_for_test};
        let cursor = |seq| Cursor { epoch: "edge-pack".to_owned(), seq };
        let batch = |from: u64, changes: Vec<Change>| {
            let to = from + changes.len() as u64;
            let changes = (from + 1..).zip(changes).collect();
            Batch {
                cursor: cursor(to), from, snapshot: None, changes,
                filtered: true, as_of_micros: None, synchronous_writes: false, synchronous_user_auth: false, blob_gc_nonce: None,
            }
        };
        // 受け口の複製：写真の後に history の stream で利用者 42（作者）・7 を受けた状態
        let edge = || {
            let replica = replica_state_for_test();
            replica.apply_replication(&Cursor::default(), Batch {
                cursor: cursor(0), from: 0, snapshot: Some(empty_snapshot_for_test()), changes: vec![],
                filtered: true, as_of_micros: None, synchronous_writes: false, synchronous_user_auth: false, blob_gc_nonce: None,
            }).unwrap();
            let users = [42, 7].into_iter().map(|id| Change::User {
                id: uuid_text(id), user: Some(User {
                    id: uuid_text(id), username: format!("user-{id}"), region: "europe".to_owned(),
                    status: "active".to_owned(), secret_key_hash: "00".repeat(32), ..Default::default()
                }),
            }).collect();
            replica.apply_replication(&cursor(0), batch(0, users)).unwrap();
            replica
        };
        let path = write_temp(&sample());
        let loaded = Loaded::read_mapped_records(&path).unwrap();
        let date = |m, d| NaiveDate::from_ymd_opt(2026, m, d).unwrap();
        let render = |replica| memories_from(&loaded, replica, &uuid_text(42), date(2, 1), date(3, 1), None, "");

        // 走行中に投稿した作者でも、走行の日付が頼まれた月に無ければ pack のまま
        let replica = edge();
        assert_eq!(render(&replica).unwrap().items.len(), 4, "initial-only author is answered from the pack");
        let run_elsewhere = vec![Change::Counts { author: uuid_text(42), rows: Vec::new() }, Change::Date(date(11, 10))];
        replica.apply_replication(&cursor(2), batch(2, run_elsewhere)).unwrap();
        assert_eq!(render(&replica).unwrap().items.len(), 4);
        // 走行中に消えた投稿を含む頁は pack で返さない
        replica.apply_replication(&cursor(4), batch(4, vec![Change::Post { id: uuid_text(2), post: None, gone: true }])).unwrap();
        assert!(render(&replica).is_none(), "a post deleted during the run falls back");

        // 走行の日付が頼まれた月に掛かる走行中の作者は pack で返さない
        let replica = edge();
        let run_here = vec![Change::Counts { author: uuid_text(42), rows: Vec::new() }, Change::Date(date(2, 15))];
        replica.apply_replication(&cursor(2), batch(2, run_here)).unwrap();
        assert!(render(&replica).is_none(), "a run author's run month falls back");
        // 走行の日付が掛かっても、走行中に投稿していない作者は pack のまま
        let replica = edge();
        replica.apply_replication(&cursor(2), batch(2, vec![Change::Date(date(2, 15))])).unwrap();
        assert_eq!(render(&replica).unwrap().items.len(), 4);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn file_round_trip_keeps_every_record() {
        let pack = sample();
        let mut bytes = Vec::new();
        pack.write_to(&mut bytes).unwrap();
        let read = HistoryPack::read_from(&bytes).unwrap();
        // NaN は PartialEq で等しくならないので、ビットで比べる
        assert_eq!(read.posts[0].latitude.to_bits(), f64::NAN.to_bits());
        assert_eq!(read.authors, pack.authors);
        assert_eq!(read.realmojis, pack.realmojis);
        assert_eq!(read.comments, pack.comments);
        assert_eq!(read.text(read.posts[0].caption), Some("こんにちは"));
        assert_eq!(read.text(read.posts[0].locality), None);
    }

    #[test]
    fn broken_files_are_rejected() {
        let mut bytes = Vec::new();
        sample().write_to(&mut bytes).unwrap();
        assert!(HistoryPack::read_from(&bytes[..bytes.len() - 1]).is_err());
        let mut bad_span = sample();
        bad_span.posts[0].comments = Span { start: 0, len: 9 };
        let mut bytes = Vec::new();
        bad_span.write_to(&mut bytes).unwrap();
        assert!(HistoryPack::read_from(&bytes).is_err());
    }

    pub(super) fn write_temp(pack: &HistoryPack) -> std::path::PathBuf {
        let path = std::env::temp_dir().join(format!("isureal-hpack-{}", Uuid::new_v4()));
        pack.write_to(std::fs::File::create(&path).unwrap()).unwrap();
        path
    }

    #[test]
    fn mapped_records_release_typed_vectors_and_preserve_selection() {
        let path = write_temp(&sample());
        let heap = Loaded::new(HistoryPack::read_from(&std::fs::read(&path).unwrap()).unwrap());
        let mapped = Loaded::read_mapped_records(&path).unwrap();
        let feb = |d| NaiveDate::from_ymd_opt(2026, 2, d).unwrap();
        for before in [None, Some((300, 3))] {
            let response = |loaded: &Loaded| {
                loaded.select(42, feb(1), feb(4), before).iter()
                    .map(|index| serde_json::to_value(loaded.post(&loaded.post_record(*index), &uuid_text(42))).unwrap())
                    .collect::<Vec<_>>()
            };
            assert_eq!(response(&mapped), response(&heap));
        }
        std::fs::remove_file(path).unwrap();
        assert_eq!(mapped.pack.posts.capacity(), 0, "post records stay in the mapping");
        assert_eq!(mapped.pack.realmojis.capacity(), 0, "reactions stay in the mapping");
        assert_eq!(mapped.pack.comments.capacity(), 0, "comments stay in the mapping");
    }

    // 最終盤のメモリの圧迫（main の依頼）：写像で読んだ pack は、ヒープに読んだ pack と同じ記録・同じ文字列を返し、
    // 文字列の領域をヒープに持たない。壊れたファイルは写像でも拒む
    #[test]
    fn mapped_pack_matches_the_heap_pack_without_copying_strings() {
        let path = write_temp(&sample());
        let heap = HistoryPack::read_from(&std::fs::read(&path).unwrap()).unwrap();
        let mapped = HistoryPack::read_mapped(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(mapped.strings.is_empty(), "strings stay in the file mapping");
        assert!(mapped.mapped.is_some());
        assert_eq!(mapped.authors, heap.authors);
        assert_eq!(mapped.realmojis, heap.realmojis);
        assert_eq!(mapped.comments, heap.comments);
        assert_eq!(mapped.posts.len(), heap.posts.len());
        for (a, b) in mapped.posts.iter().zip(&heap.posts) {
            assert_eq!(mapped.text(a.caption), heap.text(b.caption));
            assert_eq!(mapped.text(a.locality), heap.text(b.locality));
        }
        assert_eq!(mapped.text(mapped.comments[0].body), Some("comment"));
        assert_eq!(mapped.all_strings(), heap.strings);
        // 写像の pack でも Loaded の選び方・投稿の組み立ては同じ
        let (heap, mapped) = (Loaded::new(heap), Loaded::new(mapped));
        let feb = |d: u32| NaiveDate::from_ymd_opt(2026, 2, d).unwrap();
        let ids = |loaded: &Loaded, page: Vec<usize>| page.iter().map(|index| loaded.post_record(*index).id).collect::<Vec<_>>();
        assert_eq!(
            ids(&mapped, mapped.select(42, feb(1), feb(4), None)),
            ids(&heap, heap.select(42, feb(1), feb(4), None))
        );
        let author = uuid_text(42);
        assert_eq!(
            mapped.post(&mapped.pack.posts[3], &author).caption,
            heap.post(&heap.pack.posts[3], &author).caption
        );

        let mut bad_span = sample();
        bad_span.posts[0].comments = Span { start: 0, len: 9 };
        let path = write_temp(&bad_span);
        assert!(HistoryPack::read_mapped(&path).is_err());
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn select_matches_sql_order_range_and_cursor() {
        let loaded = Loaded::new(sample());
        let feb = |d: u32| NaiveDate::from_ymd_opt(2026, 2, d).unwrap();
        let ids = |page: Vec<usize>| page.iter().map(|index| loaded.post_record(*index).id).collect::<Vec<_>>();
        // 新しい順、同時刻は id の降順
        assert_eq!(ids(loaded.select(42, feb(1), feb(4), None)), [4, 3, 2, 1]);
        assert_eq!(ids(loaded.select(42, feb(2), feb(3), None)), [3, 2]);
        assert_eq!(ids(loaded.select(42, feb(1), feb(4), Some((300, 3)))), [2, 1]);
        assert!(loaded.select(7, feb(1), feb(4), None).is_empty());
    }

    #[test]
    fn export_posts_are_oldest_first_and_map_every_column() {
        let loaded = Loaded::new(sample());
        let records: Vec<_> = loaded.author_posts(42).collect();
        assert_eq!(
            records.iter().map(|post| post.id).collect::<Vec<_>>(),
            [1, 2, 3, 4]
        );
        assert_eq!(loaded.author_posts(7).len(), 0);
        let author = uuid_text(42);
        let post = loaded.post(&records[0], &author);
        assert_eq!(post.id, uuid_text(1));
        assert_eq!(post.author_id, author);
        assert_eq!(post.posting_window_id, uuid_text(9));
        assert_eq!(post.image_id, uuid_text(101));
        assert_eq!(post.caption, "こんにちは");
        assert_eq!(post.visibility, "public");
        assert_eq!(post.post_location.kind, "none");
        assert_eq!(post.post_location.latitude, None);
        assert_eq!(post.post_location.longitude, Some(1.5));
        assert_eq!(post.post_location.locality, None);
        assert_eq!(post.posted_at, micros_time(100));
    }

    #[test]
    fn period_parses_month_and_date_paths() {
        let date = |y, m, d| NaiveDate::from_ymd_opt(y, m, d).unwrap();
        assert_eq!(
            period_of("/api/memories", Some("month=2026-02")),
            Some((date(2026, 2, 1), date(2026, 3, 1)))
        );
        assert_eq!(
            period_of("/api/memories/2026-02-28", None),
            Some((date(2026, 2, 28), date(2026, 3, 1)))
        );
        assert_eq!(period_of("/api/memories", None), None);
        assert_eq!(period_of("/api/memories/xx", None), None);
    }

    #[test]
    fn uuid_text_round_trips_canonical_ids() {
        let id = "01a1bee8-16c2-71fc-b282-61d1b231e5f7";
        assert_eq!(uuid_text(uuid_value(id).unwrap()), id);
        assert!(uuid_value("01A1BEE8-16C2-71FC-B282-61D1B231E5F7").is_none());
    }
