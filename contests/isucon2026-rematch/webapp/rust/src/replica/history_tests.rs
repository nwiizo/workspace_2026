    use super::*;

    fn counts(author: &str) -> Change {
        Change::Counts {
            author: author.to_owned(),
            rows: Vec::new(),
        }
    }

    // 延長戦 15：絞った batch は番号が飛んでもよいが、増える順で (current, cursor] に収まること。絞らない batch は従来どおり連続
    #[test]
    fn filtered_batches_allow_gaps_but_stay_ordered_and_in_range() {
        let epoch = "e".to_owned();
        let current = Cursor {
            epoch: epoch.clone(),
            seq: 10,
        };
        let batch = |changes: Vec<(u64, Change)>, to: u64, filtered: bool| Batch {
            cursor: Cursor {
                epoch: epoch.clone(),
                seq: to,
            },
            from: 10,
            snapshot: None,
            changes,
            filtered,
            as_of_micros: None,
            synchronous_writes: false,
            synchronous_user_auth: false, blob_gc_nonce: None,
        };
        assert!(batch(vec![(12, counts("a")), (15, counts("b"))], 20, true).validate(&current).is_ok());
        assert!(batch(Vec::new(), 20, true).validate(&current).is_ok());
        assert!(batch(vec![(15, counts("a")), (12, counts("b"))], 20, true).validate(&current).is_err());
        assert!(batch(vec![(21, counts("a"))], 20, true).validate(&current).is_err());
        assert!(batch(vec![(12, counts("a"))], 12, false).validate(&current).is_err());
        assert!(counts("a").for_history());
    }

    // 延長戦 14：認証を取り消す書き込みだけが全複製を待つ。複製が地域内で返すのは Memories の GET だけ
    #[test]
    fn auth_mode_waits_only_for_revocations_and_history_reads_only_memories() {
        assert!(revokes_auth("/api/auth/logout"));
        assert!(revokes_auth("/api/me/account-deletion"));
        assert!(revokes_auth("/api/admin/users/u1/certification"));
        assert!(!revokes_auth("/api/auth/login"));
        assert!(!revokes_auth("/api/posts"));
        assert!(history_read(&Method::GET, "/api/memories"));
        assert!(history_read(&Method::GET, "/api/memories/2024-10-01"));
        assert!(!history_read(&Method::POST, "/api/memories"));
        assert!(!history_read(&Method::GET, "/api/me"));
        assert!(history_read(&Method::GET, "/api/me/export"));
        assert!(!history_read(&Method::GET, "/api/memoriesx"));
    }
