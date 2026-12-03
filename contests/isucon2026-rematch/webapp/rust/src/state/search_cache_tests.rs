    use super::*;

    fn entry(id: &str, username: &str, display: &str) -> UsernameEntry {
        UsernameEntry {
            id: id.to_owned(),
            username_key: username.into(),
            display_key: display.into(),
        }
    }

    // E556：差分で当てた結果は、同じ索引を最初から走査した結果と同じ（追加・表示名の変更・一致しなくなる変更）
    #[test]
    fn applied_changes_match_a_fresh_scan() {
        let mut index = BTreeMap::new();
        for (id, name, display) in [("1", "alice", "al"), ("2", "bob", "bobby"), ("3", "carol", "cc")] {
            index.insert(name.to_owned(), entry(id, name, display));
        }
        let cache = SearchCache::default();
        let queries = ["o", "al", "b", "zz", "c"];
        for query in queries {
            cache.hits(&index, query);
        }
        let changes = [
            ("4", "aaron", "obi"),   // 新しい利用者（先頭に入る）
            ("2", "bob", "zz top"),  // 表示名の変更で "b" に残り "zz" に入る
            ("3", "carol", "x"),     // 表示名の変更で "c" には利用者名で残る
            ("1", "alice", "olive"), // "al" に残り "o" に入る
        ];
        for (id, name, display) in changes {
            let next = entry(id, name, display);
            cache.apply(name, &next);
            index.insert(name.to_owned(), next);
            for query in queries {
                let cached = cache.hits.lock().unwrap().get(query).cloned().unwrap();
                let fresh = SearchCache::default().hits(&index, query);
                assert_eq!(cached.to_vec(), fresh.to_vec(), "query {query} after {name}");
            }
        }
    }
