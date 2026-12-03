use super::*;

const NAMES: &[&str] = &[
    "alice",
    "ALICE",
    "Straße",
    "STRASSE",
    "Σίσυφος",
    "ΣΊΣΥΦΟΣ",
    "ος",
    "ΟΣ",
    "İstanbul",
    "Istanbul",
    "ıstanbul",
    "é",
    "e\u{301}",
    "Ångström",
    "A\u{30a}ngstro\u{308}m",
    "ﬃ",
    "ffi",
    "ｶﾀｶﾅ",
    "カタカナ",
    "東京",
    "🤝Alice",
    "J\u{30c}",
    "%_literal",
];

const QUERIES: &[&str] = &[
    "ss", "Σ", "ς", "i", "İ", "ı", "é", "e\u{301}", "ffi", "ｶ", "カ", "東", "alice", "Å", "z", "%",
    "_", " ",
];

#[test]
fn identical_names_reuse_the_normalized_value() {
    let cache = SearchNameCache::default();
    let first = cache.normalized("Straße 東京");
    let second = cache.normalized("Straße 東京");
    assert_eq!(&*first, "strasse 東京");
    assert!(
        Arc::ptr_eq(&first, &second),
        "unchanged names must reuse their normalization"
    );
}

#[test]
fn matching_preserves_unicode_case_folding_and_ascii() {
    let cache = SearchNameCache::default();
    let mut count = 0;
    for name in NAMES {
        for query in QUERIES {
            let query = normalize_search_text(query);
            let expected = normalize_search_text(name).contains(&query);
            assert_eq!(
                cache.matches(name, &query),
                expected,
                "name={name:?} query={query:?}"
            );
            assert_eq!(cache.matches(name, &query), expected);
            count += 1;
        }
    }
    for character in 0..=127_u8 {
        let name = format!("before{}AFTER", char::from(character));
        for query in QUERIES {
            let query = normalize_search_text(query);
            assert_eq!(
                cache.matches(&name, &query),
                normalize_search_text(&name).contains(&query)
            );
            count += 1;
        }
    }
    eprintln!("name/query combinations: {count}");
}

#[test]
fn renamed_and_restored_names_use_current_inputs() {
    let cache = SearchNameCache::default();
    assert!(cache.matches("Café", "café"));
    assert!(!cache.matches("Straße", "café"));
    assert!(cache.matches("Straße", "ss"));
    assert!(cache.matches("Cafe\u{301}", "café"));
    assert!(cache.matches("Café", "café"));
}

#[test]
fn concurrent_lookups_preserve_the_input_name() {
    let cache = SearchNameCache::default();
    std::thread::scope(|scope| {
        for offset in 0..8 {
            let cache = &cache;
            scope.spawn(move || {
                for index in 0..500 {
                    let name = NAMES[(index + offset) % NAMES.len()];
                    assert_eq!(&*cache.normalized(name), normalize_search_text(name));
                }
            });
        }
    });
}

#[test]
fn cache_capacity_is_bounded_and_evicted_values_remain_valid() {
    let cache = SearchNameCache::default();
    let retained = cache.normalized("Straße");
    for index in 0..SEARCH_NAME_CACHE_LIMIT {
        cache.normalized(&format!("検証用ユーザー{index}"));
    }
    assert!(cache.entries.lock().unwrap().len() <= SEARCH_NAME_CACHE_LIMIT);
    assert_eq!(&*retained, "strasse");
    assert_eq!(&*cache.normalized("Straße"), "strasse");
}

async fn search_fixture_pool() -> Result<sqlx::PgPool, Error> {
    let url = std::env::var("SEARCH_TEST_DATABASE_URL").map_err(anyhow::Error::from)?;
    let schema = format!("search_test_{}", uuid::Uuid::new_v4().simple());
    let admin = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .connect(&url)
        .await?;
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await?;
    admin.close().await;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(1)
        .after_connect(move |connection, _| {
            let statement = format!("SET search_path TO {schema}");
            Box::pin(async move {
                sqlx::query(&statement).execute(connection).await?;
                Ok(())
            })
        })
        .connect(&url)
        .await?;
    sqlx::raw_sql(concat!(
        include_str!("../../../sql/001-schema.sql"),
        include_str!("../../../sql/003-image-directory.sql")
    ))
    .execute(&pool)
    .await?;
    sqlx::raw_sql(
        r#"
INSERT INTO users (id, username, secret_key_hash, display_name, region, account_type, bio, status)
SELECT id, id, repeat('00', 32), name, 'asia', account_type, 'bio-' || id, status
FROM (VALUES
 ('viewer', 'Café viewer', 'regular', 'active'),
 ('regular', 'Café Straße', 'regular', 'active'),
 ('certified', 'CAFÉ 東京 ﬃ', 'certified_public', 'active'),
 ('blocked', 'Café blocked', 'regular', 'active'),
 ('reverse-blocked', 'Café reverse blocked', 'regular', 'active'),
 ('deleted', 'Café deleted', 'regular', 'deleted')
) AS fixture(id, name, account_type, status);
INSERT INTO users (id, username, secret_key_hash, display_name, region)
SELECT 'page-id-' || lpad(n::text, 3, '0'), 'page_' || lpad(n::text, 3, '0'),
       repeat('00', 32),
       CASE n % 3 WHEN 0 THEN 'Café' WHEN 1 THEN 'CAFÉ' ELSE 'Café' END || ' 東京 ' || n,
       'asia' FROM generate_series(1, 75) AS n;
INSERT INTO block_relations (id, blocker_id, blocked_id)
VALUES ('forward', 'viewer', 'blocked'), ('reverse', 'reverse-blocked', 'viewer');
"#,
    )
    .execute(&pool)
    .await?;
    Ok(pool)
}

fn search_request(query: &str) -> SearchUsersRequest {
    SearchUsersRequest {
        q: query.to_owned(),
        ..Default::default()
    }
}

// Keep the original per-row normalization as the response oracle.
async fn reference_search(
    pool: &sqlx::PgPool,
    input: &SearchUsersRequest,
) -> Result<serde_json::Value, Error> {
    let users: Vec<User> = sqlx::query_as(&format!(
        "SELECT {} FROM users WHERE status='active' AND id<>$1 AND ($2='' OR (username,id)>($2,$3)) ORDER BY username,id",
        USER_COLUMNS.join(", ")
    ))
    .bind("viewer").bind(&input.before_username).bind(&input.before_id)
    .fetch_all(pool).await?;
    let blocked = get_blocked_user_ids(pool, "viewer").await?;
    let query = normalize_search_text(&input.q);
    let mut items = Vec::new();
    for mut user in users {
        if !normalize_search_text(&user.username).contains(&query)
            && !normalize_search_text(&user.display_name).contains(&query)
        {
            continue;
        }
        if blocked.contains(&user.id) {
            continue;
        }
        user.set_image_key()?;
        if user.account_type != "certified_public" {
            user.bio = String::new();
        }
        items.push(new_relationship_user_response(&user));
        if items.len() == 51 {
            break;
        }
    }
    let has_more = items.len() > 50;
    items.truncate(50);
    Ok(serde_json::to_value(SearchUsersResponse {
        items,
        has_more,
    })?)
}

async fn search_response(
    pool: &sqlx::PgPool,
    input: SearchUsersRequest,
) -> Result<serde_json::Value, Error> {
    let context = Arc::new(HandlerContext {
        db: pool.clone(),
        config: crate::config::Config {
            region: "asia".to_owned(),
            db_host: String::new(),
            db_port: String::new(),
            db_user: String::new(),
            db_password: String::new(),
            db_name: String::new(),
            log_level: "error".to_owned(),
        },
        ip_bans: crate::ip_ban::IpBanList::default(),
        window_version: tokio::sync::watch::channel(0).1,
    });
    let session = Session {
        region: "asia".to_owned(),
        token: String::new(),
        user_id: "viewer".to_owned(),
        token_hash: String::new(),
        created_at: chrono::Utc::now(),
    };
    let response = search_users_handler(State(context), Extension(session), Bind(input)).await?;
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 1024 * 1024)
        .await
        .map_err(anyhow::Error::from)?;
    Ok(serde_json::from_slice(&body)?)
}

#[tokio::test]
#[ignore = "requires SEARCH_TEST_DATABASE_URL for an isolated PostgreSQL database"]
async fn search_json_matches_original_order_and_current_names() -> Result<(), Error> {
    let pool = search_fixture_pool().await?;
    let mut count = 0;
    for query in [
        "café", "STRASSE", "σ", "東京", "ffi", "alice", "_", "%", "no-match", "PAGE",
    ] {
        let expected = reference_search(&pool, &search_request(query)).await?;
        for _ in 0..2 {
            assert_eq!(
                search_response(&pool, search_request(query)).await?,
                expected
            );
            count += 1;
        }
    }
    let mut input = search_request("café");
    loop {
        let expected = reference_search(&pool, &input).await?;
        let next = expected["items"].as_array().unwrap().last().unwrap();
        let next_username = next["username"].as_str().unwrap().to_owned();
        let next_id = next["id"].as_str().unwrap().to_owned();
        assert_eq!(search_response(&pool, input).await?, expected);
        count += 1;
        if expected["hasMore"] == false {
            break;
        }
        input = SearchUsersRequest {
            q: "café".to_owned(),
            before_username: next_username,
            before_id: next_id,
        };
    }
    for mutation in [
        "UPDATE users SET display_name = 'Straße' WHERE id = 'regular'",
        "UPDATE users SET display_name = '東京 Café' WHERE id = 'page-id-001'",
        "INSERT INTO block_relations (id, blocker_id, blocked_id) VALUES ('new-block', 'viewer', 'page-id-002')",
        "UPDATE users SET status = 'deleted' WHERE id = 'page-id-003'",
        "UPDATE users SET username = 'moved_page' WHERE id = 'page-id-004'",
        "UPDATE users SET display_name = 'Café Straße' WHERE id = 'regular'",
        "DELETE FROM block_relations WHERE id = 'new-block'",
    ] {
        sqlx::query(mutation).execute(&pool).await?;
        for query in ["café", "STRASSE"] {
            let expected = reference_search(&pool, &search_request(query)).await?;
            assert_eq!(
                search_response(&pool, search_request(query)).await?,
                expected
            );
            count += 1;
        }
    }
    eprintln!("search JSON comparisons: {count}");
    pool.close().await;
    Ok(())
}

#[tokio::test]
#[ignore = "requires SEARCH_TEST_DATABASE_URL for an isolated PostgreSQL database"]
async fn search_json_preserves_page_boundaries() -> Result<(), Error> {
    let pool = search_fixture_pool().await?;
    for count in [0_i32, 49, 50, 51, 75] {
        sqlx::query("DELETE FROM users WHERE id LIKE 'boundary-%'")
            .execute(&pool)
            .await?;
        sqlx::query(
            r#"
INSERT INTO users (id, username, secret_key_hash, display_name, region)
SELECT 'boundary-' || n, 'boundary_' || lpad(n::text, 3, '0'), repeat('00',32), '境界', 'asia'
FROM generate_series(1, $1::int) AS n
"#,
        )
        .bind(count)
        .execute(&pool)
        .await?;
        let expected = reference_search(&pool, &search_request("boundary")).await?;
        let actual = search_response(&pool, search_request("boundary")).await?;
        assert_eq!(actual, expected);
        assert_eq!(
            actual["items"].as_array().unwrap().len(),
            usize::try_from(count).unwrap().min(50)
        );
        assert_eq!(actual["hasMore"], count > 50);
    }
    pool.close().await;
    Ok(())
}

async fn owner_search(
    state: &crate::state::OwnerState,
    input: &SearchUsersRequest,
) -> Result<serde_json::Value, Error> {
    let query = normalize_search_text(&input.q);
    let cursor = (!input.before_username.is_empty())
        .then_some((input.before_username.as_str(), input.before_id.as_str()));
    let users = state.search_users("viewer", cursor, &query, 51);
    Ok(serde_json::to_value(search_users_response(users))?)
}

// 状態の持ち主のメモリ検索が、DB の照合順序（C.UTF-8）での元の SQL と同じ JSON を返す
#[tokio::test]
#[ignore = "requires SEARCH_TEST_DATABASE_URL (C.UTF-8 collation) for an isolated PostgreSQL database"]
async fn owner_search_matches_database_order_pages_and_mutations() -> Result<(), Error> {
    let pool = search_fixture_pool().await?;
    // 区切り文字・大文字・数字・非 ASCII が混ざる利用者名で並び順の差を出す
    sqlx::raw_sql(
        r#"
INSERT INTO users (id, username, secret_key_hash, display_name, region)
SELECT 'mix-' || n, name, repeat('00', 32), 'Café mix', 'asia'
FROM (VALUES (1, 'mirene.5281'), (2, 'mirene5281'), (3, 'mirene_5281'), (4, 'mirene-5281'),
             (5, 'Mirene9'), (6, 'mirène'), (7, 'mirene'), (8, 'mirene.52810')) AS m(n, name);
"#,
    )
    .execute(&pool)
    .await?;
    let state = crate::state::OwnerState::load(pool.clone()).await?;
    let mut count = 0;
    let queries = [
        "café", "STRASSE", "σ", "東京", "ffi", "_", "%", "no-match", "PAGE", "mirene", ".",
    ];
    for query in queries {
        assert_eq!(
            owner_search(&state, &search_request(query)).await?,
            reference_search(&pool, &search_request(query)).await?,
            "query={query}"
        );
        count += 1;
    }
    for query in ["café", "page", "e"] {
        let mut input = search_request(query);
        loop {
            let expected = reference_search(&pool, &input).await?;
            assert_eq!(
                owner_search(&state, &input).await?,
                expected,
                "query={query}"
            );
            count += 1;
            let Some(next) = expected["items"].as_array().unwrap().last() else {
                break;
            };
            if expected["hasMore"] == false {
                break;
            }
            input = SearchUsersRequest {
                q: query.to_owned(),
                before_username: next["username"].as_str().unwrap().to_owned(),
                before_id: next["id"].as_str().unwrap().to_owned(),
            };
        }
    }
    // 任意のカーソル（存在しない利用者名・同名で id が前後）
    for (name, id) in [
        ("mirene", "zzz"),
        ("mirene", ""),
        ("mirene.5281", "mix-0"),
        ("page_050", "a"),
        ("~", ""),
    ] {
        let input = SearchUsersRequest {
            q: "e".to_owned(),
            before_username: name.to_owned(),
            before_id: id.to_owned(),
        };
        assert_eq!(
            owner_search(&state, &input).await?,
            reference_search(&pool, &input).await?,
            "cursor=({name},{id})"
        );
        count += 1;
    }
    for mutation in [
        "UPDATE users SET display_name = 'Straße' WHERE id = 'regular'",
        "INSERT INTO block_relations (id, blocker_id, blocked_id) VALUES ('new-block', 'page-id-002', 'viewer')",
        "UPDATE users SET status = 'deleted' WHERE id = 'page-id-003'",
        "UPDATE users SET account_type = 'certified_public' WHERE id = 'page-id-005'",
        "DELETE FROM block_relations WHERE id = 'forward'",
    ] {
        sqlx::query(mutation).execute(&pool).await?;
        state.reload().await;
        for query in ["café", "STRASSE", "page"] {
            assert_eq!(
                owner_search(&state, &search_request(query)).await?,
                reference_search(&pool, &search_request(query)).await?,
                "after {mutation}: query={query}"
            );
            count += 1;
        }
    }
    eprintln!("owner search JSON comparisons: {count}");
    pool.close().await;
    Ok(())
}

// get_user が使う持ち主のメモリの（ブロック, 友達）が、DB の is_blocked / get_friend_ids と一致する。
// 書き込みのコミット後の組単位の読み直し（refresh_relationship）と、初期化後の reload の後も比べる。
#[tokio::test]
#[ignore = "requires SEARCH_TEST_DATABASE_URL (C.UTF-8 collation) for an isolated PostgreSQL database"]
async fn owner_relation_matches_database_blocks_and_friends() -> Result<(), Error> {
    let pool = search_fixture_pool().await?;
    sqlx::raw_sql(
        r#"
INSERT INTO friendships (id, user_low_id, user_high_id)
VALUES ('f1', 'regular', 'viewer'), ('f2', 'certified', 'page-id-001');
"#,
    )
    .execute(&pool)
    .await?;
    let state = crate::state::OwnerState::load(pool.clone()).await?;
    let people = [
        "viewer",
        "regular",
        "certified",
        "blocked",
        "reverse-blocked",
        "deleted",
        "page-id-001",
        "missing",
    ];
    async fn compare(
        pool: &sqlx::PgPool,
        state: &crate::state::OwnerState,
        people: &[&str],
        label: &str,
    ) -> Result<usize, Error> {
        let mut count = 0;
        for a in people {
            let friends = get_friend_ids(pool, a).await?;
            for b in people {
                let expected = (
                    is_blocked(pool, a, b).await?,
                    friends.iter().any(|id| id == b),
                );
                assert_eq!(state.relation(a, b), expected, "{label}: ({a}, {b})");
                count += 1;
            }
        }
        Ok(count)
    }
    let mut count = compare(&pool, &state, &people, "initial").await?;
    for (mutation, a, b) in [
        (
            "INSERT INTO block_relations (id, blocker_id, blocked_id) VALUES ('b3', 'regular', 'viewer')",
            "regular",
            "viewer",
        ),
        (
            "DELETE FROM friendships WHERE id = 'f1'",
            "viewer",
            "regular",
        ),
        (
            "DELETE FROM block_relations WHERE id = 'reverse'",
            "viewer",
            "reverse-blocked",
        ),
        (
            "INSERT INTO friendships (id, user_low_id, user_high_id) VALUES ('f3', 'page-id-001', 'viewer')",
            "viewer",
            "page-id-001",
        ),
    ] {
        sqlx::query(mutation).execute(&pool).await?;
        state.refresh_relationship(a, b).await;
        count += compare(&pool, &state, &people, mutation).await?;
    }
    sqlx::query("DELETE FROM block_relations WHERE id = 'forward'")
        .execute(&pool)
        .await?;
    state.reload().await;
    count += compare(&pool, &state, &people, "after reload").await?;
    eprintln!("owner relation comparisons: {count}");
    pool.close().await;
    Ok(())
}
