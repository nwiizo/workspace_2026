    use super::*;

    #[tokio::test]
    async fn authority_pin_is_replicated_before_region_change_and_reset_by_initialize() {
        let state = state();
        let mut moved = user("alice");
        moved.region = "america".to_owned();
        let pin = Change::SessionAuthority { user_id: "alice".to_owned(), region: "europe".to_owned() };
        assert!(pin.for_history());
        let pin: Change = serde_json::from_slice(&serde_json::to_vec(&pin).unwrap()).unwrap();
        let mut inner = Inner::default();
        pin.apply(&mut inner);
        Change::User { id: "alice".to_owned(), user: Some(moved) }.apply(&mut inner);
        let snapshot: Snapshot = serde_json::from_slice(&serde_json::to_vec(&Snapshot(inner)).unwrap()).unwrap();
        let applied = state.apply_replication(&Cursor::default(), Batch {
            cursor: Cursor { epoch: "pinned".to_owned(), seq: 0 }, from: 0,
            snapshot: Some(snapshot), changes: vec![], filtered: false,
            as_of_micros: None, synchronous_writes: true, synchronous_user_auth: false, blob_gc_nonce: None,
        }).unwrap();
        assert_eq!(state.user("alice").unwrap().region, "america");
        assert_eq!(state.session_authority("alice").as_deref(), Some("europe"));
        state.apply_replication(&applied, Batch {
            cursor: Cursor { epoch: "initialized".to_owned(), seq: 0 }, from: 0,
            snapshot: Some(empty_snapshot_for_test()), changes: vec![], filtered: false,
            as_of_micros: None, synchronous_writes: true, synchronous_user_auth: false, blob_gc_nonce: None,
        }).unwrap();
        assert!(state.inner.read().unwrap().session_authorities.is_empty());
    }

    // 延長戦 14：複製は件数の差分を当てた作者を「走行中に変わった作者」として覚える（Memories・export を中継に回す）。
    // 写真（Snapshot）にも載るので、途中で繋がった複製も同じ集合を持つ
    #[test]
    fn counts_change_marks_the_author_as_changed_in_run() {
        let mut inner = Inner::default();
        assert!(!inner.run_authors.contains("a1"));
        Change::Counts {
            author: "a1".to_owned(),
            rows: Vec::new(),
        }
        .apply(&mut inner);
        assert!(inner.run_authors.contains("a1"));
        assert!(!inner.run_authors.contains("a2"));
        let copied: Inner = serde_json::from_slice(&serde_json::to_vec(&inner).unwrap()).unwrap();
        assert!(copied.run_authors.contains("a1"));
    }

    fn reaction(post_id: &str, reactor_id: &str, image_id: &str) -> RealMoji {
        RealMoji {
            id: format!("{post_id}-{reactor_id}-{image_id}"),
            post_id: post_id.to_owned(),
            reactor_id: reactor_id.to_owned(),
            image_id: image_id.to_owned(),
            reaction_type: "smile".to_owned(),
            created_at: chrono::Utc::now(),
            replaced_at: None,
            deleted_at: None,
        }
    }

    fn engagement(post_id: &str, realmojis: Vec<RealMoji>) -> Change {
        Change::Engagement {
            post_id: post_id.to_owned(),
            comments: Vec::new(),
            realmojis,
            engagers: HashSet::new(),
        }
    }

    // E504：複製は、走行中に一覧を書き換えた投稿の初期の RealMoji を今の一覧で判定し、書き換えの無い投稿は初期データに任せる。
    // 期間外の投稿の読み直し（空の一覧）と期間の刈り込み（一覧が消える）は、どちらも返さない側に倒れる。写真にも載る
    #[tokio::test]
    async fn engagement_change_decides_initial_realmoji_images() {
        let mut inner = Inner::default();
        engagement("p1", vec![reaction("p1", "bob", "new-image")]).apply(&mut inner);
        engagement("p2", Vec::new()).apply(&mut inner);
        engagement("p3", vec![reaction("p3", "bob", "kept")]).apply(&mut inner);
        inner.realmojis.remove("p3");
        let copied: Inner = serde_json::from_slice(&serde_json::to_vec(&inner).unwrap()).unwrap();
        let db = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://test-only@127.0.0.1:1/unused")
            .unwrap();
        for state in [
            OwnerState::from_inner(db.clone(), inner),
            OwnerState::from_inner(db, copied),
        ] {
            assert!(state.initial_realmoji_current("untouched", "bob", "old-image"));
            assert!(state.initial_realmoji_current("p1", "bob", "new-image"));
            assert!(
                !state.initial_realmoji_current("p1", "bob", "old-image"),
                "replaced"
            );
            assert!(
                !state.initial_realmoji_current("p1", "carol", "new-image"),
                "other reactor"
            );
            assert!(
                !state.initial_realmoji_current("p2", "bob", "old-image"),
                "deleted or out of window"
            );
            assert!(
                !state.initial_realmoji_current("p3", "bob", "kept"),
                "pruned list"
            );
        }
    }

    // E530：検索の覚えは、持ち主の登録（apply_user）と複製の差分（Change::User）の後に新しい利用者を含む。
    // カーソルは利用者名の順で後ろから続く
    #[tokio::test]
    async fn search_cache_follows_new_users_and_cursor() {
        let state = state();
        state.record_registered_user(user("alice_a")).await;
        state.record_registered_user(user("alice_c")).await;
        let names = |found: Vec<User>| found.into_iter().map(|u| u.username).collect::<Vec<_>>();
        assert_eq!(
            names(state.search_users("viewer", None, "alice", 10)),
            ["alice_a", "alice_c"]
        );
        state.record_registered_user(user("alice_b")).await;
        assert_eq!(
            names(state.search_users("viewer", None, "alice", 10)),
            ["alice_a", "alice_b", "alice_c"]
        );
        {
            let mut inner = state.inner.write().unwrap();
            Change::User {
                id: "alice_d".to_owned(),
                user: Some(user("alice_d")),
            }
            .apply(&mut inner);
        }
        assert_eq!(
            names(state.search_users("viewer", Some(("alice_b", "alice_b")), "alice", 10)),
            ["alice_c", "alice_d"]
        );
        assert_eq!(
            names(state.search_users("alice_c", None, "alice", 2)),
            ["alice_a", "alice_b"]
        );
    }

    // E885：複製の Change::User は検索の覚えを全部は消さず、表示名の変更を覚えている検索語へ差分で当てる
    #[tokio::test]
    async fn replica_user_changes_update_search_hits_without_clearing() {
        let state = state();
        let apply = |user: Option<User>, id: &str| {
            let mut inner = state.inner.write().unwrap();
            Change::User {
                id: id.to_owned(),
                user,
            }
            .apply(&mut inner);
        };
        let found = |query: &str| {
            state
                .search_users("viewer", None, query, 10)
                .into_iter()
                .map(|u| u.username)
                .collect::<Vec<_>>()
        };
        apply(Some(user("bob_x")), "bob_x");
        apply(Some(user("alice_a")), "alice_a");
        assert!(found("carol").is_empty());
        assert_eq!(found("alice"), ["alice_a"]);
        let carol = || User {
            display_name: "Carol".to_owned(),
            ..user("bob_x")
        };
        // 表示名が変わった：覚えている検索語の結果へ差分で入る
        apply(Some(carol()), "bob_x");
        assert_eq!(found("carol"), ["bob_x"]);
        // 名前の変わらない更新（プロフィール画像）では結果は変わらない
        apply(
            Some(User {
                profile_image_id: Some("image".to_owned()),
                ..carol()
            }),
            "bob_x",
        );
        assert_eq!(found("carol"), ["bob_x"]);
        assert_eq!(found("alice"), ["alice_a"]);
        // 表示名を戻すと外れる
        apply(Some(user("bob_x")), "bob_x");
        assert!(found("carol").is_empty());
        // 退会・消えた利用者は覚えに残っても検索には出ない
        apply(
            Some(User {
                status: "deleted".to_owned(),
                ..user("alice_a")
            }),
            "alice_a",
        );
        assert!(found("alice").is_empty());
        apply(None, "alice_a");
        assert!(found("alice").is_empty());
        apply(Some(user("alice_a")), "alice_a");
        assert_eq!(found("alice"), ["alice_a"]);
    }

    // E518：登録の行をそのまま当てると、読み直しと同じく利用者と利用者名の索引に入る
    #[tokio::test]
    async fn registered_user_is_applied_without_a_read_back() {
        let state = state();
        state.record_registered_user(user("newcomer")).await;
        assert_eq!(
            state.user("newcomer").map(|u| u.username),
            Some("newcomer".to_owned())
        );
        assert!(
            state
                .inner
                .read()
                .unwrap()
                .by_username
                .contains_key("newcomer")
        );
    }

    fn cursor(seq: u64) -> Cursor {
        Cursor {
            epoch: "test-epoch".to_owned(),
            seq,
        }
    }

    fn user(id: &str) -> User {
        User {
            id: id.to_owned(),
            username: id.to_owned(),
            region: "europe".to_owned(),
            status: "active".to_owned(),
            ..User::default()
        }
    }

    fn state() -> OwnerState {
        let db = sqlx::postgres::PgPoolOptions::new()
            .connect_lazy("postgres://test-only@127.0.0.1:1/unused")
            .unwrap();
        OwnerState::from_inner(db, Inner::default())
    }

    fn delta(from: u64, changes: Vec<Change>) -> Batch {
        let through = from + changes.len() as u64;
        Batch {
            cursor: cursor(through),
            from,
            snapshot: None,
            changes: changes
                .into_iter()
                .enumerate()
                .map(|(i, c)| (from + i as u64 + 1, c))
                .collect(),
            filtered: false,
            as_of_micros: None,
            synchronous_writes: false, synchronous_user_auth: false, blob_gc_nonce: None,
        }
    }

    #[tokio::test]
    async fn mirrored_block_and_session_revocation_change_authorization() {
        let state = state();
        let mut source = Inner::default();
        source.users.insert("alice".to_owned(), Arc::new(user("alice")));
        source.users.insert("bob".to_owned(), Arc::new(user("bob")));
        source.sessions.insert(
            "hashed-token".to_owned(),
            CachedSession {
                user_id: "alice".to_owned(),
                created_at: Utc::now(),
            },
        );
        source.sessions_by_user.insert(
            "alice".to_owned(),
            ["hashed-token".to_owned()].into_iter().collect(),
        );
        let batch = Batch {
            cursor: cursor(0),
            from: 0,
            snapshot: Some(Snapshot(source)),
            changes: Vec::new(),
            filtered: false,
            as_of_micros: None,
            synchronous_writes: false, synchronous_user_auth: false, blob_gc_nonce: None,
        };
        let current = state.apply_replication(&Cursor::default(), batch).unwrap();
        assert!(state.session("hashed-token").is_some());
        let next = state
            .apply_replication(
                &current,
                delta(
                    0,
                    vec![Change::Relationship {
                        a: "alice".to_owned(),
                        b: "bob".to_owned(),
                        friend: true,
                        blocked: false,
                        a_follows: false,
                        b_follows: false,
                    }],
                ),
            )
            .unwrap();
        assert_eq!(state.profile_relationship("bob", "alice"), (false, true));
        state
            .apply_replication(
                &next,
                delta(
                    1,
                    vec![
                        Change::Relationship {
                            a: "alice".to_owned(),
                            b: "bob".to_owned(),
                            friend: false,
                            blocked: true,
                            a_follows: false,
                            b_follows: false,
                        },
                        Change::Sessions {
                            user_id: "alice".to_owned(),
                            rows: Vec::new(),
                        },
                    ],
                ),
            )
            .unwrap();
        assert_eq!(state.profile_relationship("bob", "alice"), (true, false));
        assert!(state.session("hashed-token").is_none());
    }

    // W8：受け口の following フィードは複製の follows だけで答えるので、フォローと解除がそのまま届くこと
    #[tokio::test]
    async fn mirrored_follow_and_unfollow_change_followees() {
        let state = state();
        let snapshot = Batch {
            cursor: cursor(0),
            from: 0,
            snapshot: Some(Snapshot(Inner::default())),
            changes: Vec::new(),
            filtered: false,
            as_of_micros: None,
            synchronous_writes: false, synchronous_user_auth: false, blob_gc_nonce: None,
        };
        let current = state.apply_replication(&Cursor::default(), snapshot).unwrap();
        let relationship = |a_follows, b_follows| Change::Relationship {
            a: "alice".to_owned(),
            b: "bob".to_owned(),
            friend: false,
            blocked: false,
            a_follows,
            b_follows,
        };
        let next = state
            .apply_replication(&current, delta(0, vec![relationship(true, false)]))
            .unwrap();
        assert!(state.followees("alice").contains("bob"));
        assert!(state.followees("bob").is_empty());
        state
            .apply_replication(&next, delta(1, vec![relationship(false, true)]))
            .unwrap();
        assert!(state.followees("alice").is_empty());
        assert!(state.followees("bob").contains("alice"));
    }

    #[tokio::test]
    async fn invalid_batch_cannot_partially_change_users() {
        let state = state();
        let mut batch = delta(
            10,
            vec![Change::User {
                id: "alice".to_owned(),
                user: Some(user("alice")),
            }],
        );
        batch.changes[0].0 = 12;
        assert!(state.apply_replication(&cursor(10), batch).is_err());
        assert!(state.user("alice").is_none());
    }

    #[tokio::test]
    async fn initialization_disables_old_state_before_running_reset() {
        let state = state();
        state.begin_replication_initialize();
        assert!(state.disabled.load(Ordering::Acquire));
        let batch = Batch {
            cursor: cursor(0),
            from: 0,
            snapshot: Some(Snapshot(Inner::default())),
            changes: Vec::new(),
            filtered: false,
            as_of_micros: None,
            synchronous_writes: false, synchronous_user_auth: false, blob_gc_nonce: None,
        };
        state.apply_replication(&Cursor::default(), batch).unwrap();
        assert!(!state.disabled.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn initializing_snapshot_removes_previous_sessions_users_and_counts() {
        let state = state();
        state
            .apply_replication(
                &cursor(0),
                delta(
                    0,
                    vec![Change::User {
                        id: "alice".to_owned(),
                        user: Some(user("alice")),
                    }],
                ),
            )
            .unwrap();
        let mut fresh = Inner::default();
        let date = NaiveDate::from_ymd_opt(2026, 11, 8).unwrap();
        fresh.tracked_dates.insert(date);
        fresh.day_counts.insert(("bob".to_owned(), date), (1, 2));
        let batch = Batch {
            cursor: Cursor {
                epoch: "new-epoch".to_owned(),
                seq: 0,
            },
            from: 0,
            snapshot: Some(Snapshot(fresh)),
            changes: Vec::new(),
            filtered: false,
            as_of_micros: None,
            synchronous_writes: false, synchronous_user_auth: false, blob_gc_nonce: None,
        };
        // The wire encoding has tuple keys, omitted optional PostLocation fields and
        // chrono dates; exercise the actual JSON transport rather than only in-memory apply.
        let bytes = serde_json::to_vec(&batch).unwrap();
        let batch: Batch = serde_json::from_slice(&bytes).unwrap();
        state.apply_replication(&cursor(1), batch).unwrap();
        assert!(state.user("alice").is_none());
        assert_eq!(state.day_counts("bob", date), Some((1, 2)));
        assert!(state.session("old-token").is_none());
    }

    // census：状態の件数を 1 行で出す（値は件数だけ）
    #[tokio::test]
    async fn census_counts_the_main_collections() {
        let state = state();
        state
            .apply_replication(
                &cursor(0),
                delta(
                    0,
                    vec![Change::User {
                        id: "alice".to_owned(),
                        user: Some(user("alice")),
                    }],
                ),
            )
            .unwrap();
        let line = state.census();
        assert!(line.starts_with("users=1 sessions=0 posts=0"), "{line}");
        assert!(line.contains("image_index=0/0/0MB journal=0"), "{line}");
    }

    // N2：複製が新しい画像を手元の写しで返す条件（visible_post_image・visible_profile_image）は、履歴の複製が受ける
    // 差分（投稿の削除・退会・プロフィール画像の変更）で外れる。外れたら複製は持ち主へ中継し、asia1 が 403 を返す
    #[tokio::test]
    async fn replicated_deletes_withdrawals_and_profile_changes_hide_new_images() {
        let state = state();
        let mut alice = user("alice");
        alice.secret_key_hash = "alice-key".to_owned();
        alice.profile_image_id = Some("img-profile-1".to_owned());
        let post = Post {
            id: "post-1".to_owned(),
            author_id: "alice".to_owned(),
            posting_window_id: "w-1".to_owned(),
            image_id: "img-post-1".to_owned(),
            caption: String::new(),
            visibility: "public".to_owned(),
            post_location: crate::post_model::PostLocation::default(),
            posted_at: Utc::now(),
            on_time_deadline: Utc::now(),
            window_ended_at: None,
        };
        let changes = vec![
            Change::User {
                id: "alice".to_owned(),
                user: Some(alice.clone()),
            },
            Change::Post {
                id: "post-1".to_owned(),
                post: Some(post),
                gone: false,
            },
        ];
        assert!(changes.iter().all(Change::for_history));
        let next = state
            .apply_replication(&cursor(0), delta(0, changes))
            .unwrap();
        assert_eq!(
            state.visible_post_image("img-post-1").as_deref(),
            Some("alice-key")
        );
        assert_eq!(
            state.visible_profile_image("img-profile-1").as_deref(),
            Some("alice-key")
        );
        assert_eq!(state.visible_post_image("img-other"), None);

        // 投稿の削除（持ち主は読み直しで行なしを確かめ、post: None・gone で送る）
        let mut changed = alice.clone();
        changed.profile_image_id = Some("img-profile-2".to_owned());
        let next = state
            .apply_replication(
                &next,
                delta(
                    2,
                    vec![
                        Change::Post {
                            id: "post-1".to_owned(),
                            post: None,
                            gone: true,
                        },
                        // プロフィール画像の変更
                        Change::User {
                            id: "alice".to_owned(),
                            user: Some(changed.clone()),
                        },
                    ],
                ),
            )
            .unwrap();
        assert_eq!(state.visible_post_image("img-post-1"), None);
        assert_eq!(state.visible_profile_image("img-profile-1"), None);
        assert_eq!(
            state.visible_profile_image("img-profile-2").as_deref(),
            Some("alice-key")
        );

        // 退会
        changed.status = "deleted".to_owned();
        state
            .apply_replication(
                &next,
                delta(
                    4,
                    vec![Change::User {
                        id: "alice".to_owned(),
                        user: Some(changed),
                    }],
                ),
            )
            .unwrap();
        assert_eq!(state.visible_profile_image("img-profile-2"), None);
    }
