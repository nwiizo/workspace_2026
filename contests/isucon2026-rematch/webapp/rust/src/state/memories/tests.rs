    use super::*;
    use chrono::TimeZone;

    fn post(id: &str, at: i64, date: (i32, u32, u32)) -> HistoryPost {
        HistoryPost {
            post: Post {
                id: id.to_owned(),
                author_id: "a".to_owned(),
                posting_window_id: "w".to_owned(),
                image_id: format!("img-{id}"),
                caption: String::new(),
                visibility: "public".to_owned(),
                post_location: crate::post::PostLocation {
                    kind: "none".to_owned(),
                    latitude: None,
                    longitude: None,
                    locality: None,
                },
                posted_at: Utc.timestamp_opt(at, 0).unwrap(),
                on_time_deadline: Utc.timestamp_opt(at, 0).unwrap(),
                window_ended_at: None,
            },
            local_date: NaiveDate::from_ymd_opt(date.0, date.1, date.2).unwrap(),
            realmojis: Vec::new(),
            comments: Vec::new(),
        }
    }

    fn history(posts: Vec<HistoryPost>) -> AuthorHistory {
        let mut history = AuthorHistory::default();
        for post in posts {
            history
                .posts
                .insert((post.post.posted_at, post.post.id.clone()), post);
        }
        history
    }

    #[test]
    fn select_orders_newest_first_with_date_range_and_cursor() {
        let h = history(vec![
            post("p1", 100, (2026, 1, 31)),
            post("p2", 200, (2026, 2, 1)),
            post("p3", 300, (2026, 2, 28)),
            post("p4", 300, (2026, 2, 28)), // 同時刻は id の降順
            post("p5", 400, (2026, 3, 1)),
        ]);
        let feb = NaiveDate::from_ymd_opt(2026, 2, 1).unwrap();
        let mar = NaiveDate::from_ymd_opt(2026, 3, 1).unwrap();
        let ids = |page: Vec<HistoryPost>| page.into_iter().map(|p| p.post.id).collect::<Vec<_>>();
        assert_eq!(ids(select(&h, feb, mar, None)), ["p4", "p3", "p2"]);
        let cursor = (Utc.timestamp_opt(300, 0).unwrap(), "p4".to_owned());
        assert_eq!(ids(select(&h, feb, mar, Some(&cursor))), ["p3", "p2"]);
        let cursor = (Utc.timestamp_opt(300, 0).unwrap(), "p3".to_owned());
        assert_eq!(ids(select(&h, feb, mar, Some(&cursor))), ["p2"]);
    }

    #[test]
    fn select_returns_one_extra_item_for_has_more() {
        let posts = (0..60)
            .map(|i| post(&format!("p{i:02}"), i, (2026, 2, 1)))
            .collect();
        let h = history(posts);
        let day = NaiveDate::from_ymd_opt(2026, 2, 1).unwrap();
        let page = select(&h, day, day.succ_opt().unwrap(), None);
        assert_eq!(page.len(), PAGE_SIZE + 1);
        assert_eq!(page[0].post.id, "p59");
    }

    #[test]
    fn index_versions_reject_stale_loads_and_unknown_posts_bump_epoch() {
        let mut index = MemoryIndex::default();
        let (v0, e0) = (index.version("a"), index.epoch);
        index.touch("a");
        assert_ne!(index.version("a"), v0);
        assert!(index.author_of(None, "unknown").is_none());
        assert_ne!(index.epoch, e0);
        index.insert("a", history(vec![post("p1", 1, (2026, 1, 1))]));
        assert_eq!(index.author_of(None, "p1").as_deref(), Some("a"));
        assert!(index.post_mut("p1").is_some());
        index.forget("a");
        assert!(index.post_mut("p1").is_none());
        let epoch = index.epoch;
        index.clear();
        assert!(index.authors.is_empty() && index.epoch > epoch);
    }

    #[test]
    fn rss_cap_blocks_store_only_above_limit() {
        // 読めなければ従来どおり（作者数の上限だけ）、上限ちょうどまでは保存、超えたら保存しない
        assert!(rss_allows_store(None, 100));
        assert!(rss_allows_store(Some(100), 100));
        assert!(!rss_allows_store(Some(101), 100));
        assert!(!rss_allows_store(Some(u64::MAX), 1900 * 1024 * 1024));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn resident_bytes_reads_proc_statm() {
        let resident = resident_bytes().expect("/proc/self/statm");
        assert!(resident > 0 && resident < (1 << 40), "{resident}");
    }

    #[test]
    fn micros_matches_database_precision() {
        let at = Utc.timestamp_opt(10, 123_456_789).unwrap();
        assert_eq!(micros(at).timestamp_subsec_nanos(), 123_456_000);
    }
