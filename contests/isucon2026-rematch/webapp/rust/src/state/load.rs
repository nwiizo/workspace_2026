//! 持ち主のメモリを DB から読み込む（起動時・初期化の後）：利用者・関係・投稿・反応・期間・日ごとの件数・セッションのログ
use super::*;
use crate::post_model::POST_COLUMNS;
use crate::user::USER_COLUMNS;

pub(super) async fn load_inner(db: &PgPool) -> Result<Inner, Error> {
    let mut inner = Inner::default();
    let users: Vec<User> =
        sqlx::query_as(&format!("SELECT {} FROM users", USER_COLUMNS.join(", ")))
            .fetch_all(db)
            .await?;
    for mut user in users {
        user.set_image_key()?;
        if let Some(image_id) = &user.profile_image_id {
            inner
                .profile_by_image
                .insert(image_id.clone(), user.id.clone());
        }
        inner
            .by_username
            .insert(user.username.clone(), UsernameEntry::new(&user));
        inner.users.insert(user.id.clone(), Arc::new(user));
    }
    let sessions: Vec<(String, String, DateTime<Utc>)> = sqlx::query_as(
        "SELECT token_hash, user_id, created_at FROM login_sessions WHERE active = true",
    )
    .fetch_all(db)
    .await?;
    for (token_hash, user_id, created_at) in sessions {
        inner
            .sessions_by_user
            .entry(user_id.clone())
            .or_default()
            .insert(token_hash.clone());
        inner.sessions.insert(
            token_hash,
            CachedSession {
                user_id,
                created_at,
            },
        );
    }
    // I3：asia1 の追記ログのログイン・ログアウトを、PG の有効なセッションの上に順に重ねる
    if let Some(log) = crate::session_log::log() {
        let applied = log
            .replay(|record| inner.apply_session_record(record))
            .map_err(anyhow::Error::from)?;
        logger::info(&format!("session log replayed: {applied} records"));
    }
    inner.session_generation = crate::regional_session::owner_generation();
    inner.windows = load_windows(db).await?;
    let dates: Vec<NaiveDate> = inner
        .windows
        .values()
        .map(|window| window.local_date)
        .collect();
    for (author, date, active, deleted) in load_day_counts(db, &dates, None).await? {
        inner.day_counts.insert((author, date), (active, deleted));
    }
    inner.tracked_dates = dates.into_iter().collect();
    let edges: Vec<(String, String)> =
        sqlx::query_as("SELECT user_low_id, user_high_id FROM friendships")
            .fetch_all(db)
            .await?;
    for (low, high) in edges {
        add_edge(&mut inner.friends, &low, &high);
    }
    let blocks: Vec<(String, String)> =
        sqlx::query_as("SELECT blocker_id, blocked_id FROM block_relations")
            .fetch_all(db)
            .await?;
    for (blocker, blocked) in blocks {
        add_edge(&mut inner.blocks, &blocker, &blocked);
    }
    let follows: Vec<(String, String)> =
        sqlx::query_as("SELECT follower_id, followee_id FROM follows")
            .fetch_all(db)
            .await?;
    for (follower, followee) in follows {
        set_follow(&mut inner.follows, &follower, &followee, true);
    }
    for post in load_active_posts(db, None).await? {
        insert_post(&mut inner, post);
    }
    let (comments, realmojis) = load_interactions(db, None).await?;
    add_engagers(&mut inner.engagers, &comments, &realmojis);
    for comment in comments {
        inner
            .comments
            .entry(comment.post_id.clone())
            .or_default()
            .push(comment);
    }
    for reaction in realmojis {
        inner
            .realmojis
            .entry(reaction.post_id.clone())
            .or_default()
            .push(reaction);
    }
    let active_ids: Vec<String> = inner.windows.values().map(|w| w.id.clone()).collect();
    let rows: Vec<(String, String, String)> = sqlx::query_as(
        "SELECT posting_window_id, user_id, id FROM notifications WHERE posting_window_id = ANY($1)",
    )
    .bind(&active_ids)
    .fetch_all(db)
    .await?;
    for (window_id, user_id, id) in rows {
        inner
            .notifications
            .entry(window_id)
            .or_default()
            .insert(user_id, id);
    }
    Ok(inner)
}

/// 日付ごとの投稿数（`posting-window/current` と投稿の可否の判定と同じ数え方：同じ日付のどの地域の期間の投稿も数える）
pub(super) async fn load_day_counts(
    db: &PgPool,
    dates: &[NaiveDate],
    author: Option<&str>,
) -> Result<Vec<(String, NaiveDate, i64, i64)>, Error> {
    if dates.is_empty() {
        return Ok(Vec::new());
    }
    Ok(sqlx::query_as(
        r#"
   SELECT p.author_id, w.local_date,
          count(*) FILTER (WHERE p.deleted_at IS NULL),
          count(*) FILTER (WHERE p.deleted_at IS NOT NULL)
   FROM posts p JOIN posting_windows w ON w.id = p.posting_window_id
   WHERE w.local_date = ANY($1) AND ($2::text IS NULL OR p.author_id = $2)
   GROUP BY p.author_id, w.local_date
  "#,
    )
    .bind(dates)
    .bind(author)
    .fetch_all(db)
    .await?)
}

pub(super) async fn load_windows(db: &PgPool) -> Result<FastMap<String, PostingWindow>, Error> {
    let windows: Vec<PostingWindow> = sqlx::query_as(
        "SELECT id, region, local_date, starts_at, on_time_deadline, ended_at FROM posting_windows WHERE ended_at IS NULL",
    )
    .fetch_all(db)
    .await?;
    Ok(windows
        .into_iter()
        .map(|window| (window.region.clone(), window))
        .collect())
}


/// 有効な期間の削除されていない投稿（`post_id` を指定するとその1件だけ）
pub(super) async fn load_active_posts(db: &PgPool, post_id: Option<&str>) -> Result<Vec<Post>, Error> {
    Ok(sqlx::query_as(&format!(
        r#"
   SELECT {POST_COLUMNS}
   FROM posts p JOIN posting_windows w ON w.id = p.posting_window_id
   WHERE w.ended_at IS NULL AND p.deleted_at IS NULL AND ($1::text IS NULL OR p.id = $1)
  "#
    ))
    .bind(post_id)
    .fetch_all(db)
    .await?)
}

/// 有効な期間の投稿への、現在の RealMoji とコメントの作者（`recommendation_scores` の「友達の反応」。作者の状態は読むときに確かめる）。
/// `load_interactions` が読む行と条件が同じなので、その結果から作る（refactor-R1：別の SQL で同じ条件を二重に持たない）
pub(super) fn add_engagers(
    engagers: &mut FastMap<String, HashSet<String>>,
    comments: &[crate::comment_model::Comment],
    realmojis: &[crate::realmoji::RealMoji],
) {
    let comment_authors = comments.iter().map(|c| (&c.post_id, &c.author_id));
    let reactors = realmojis.iter().map(|r| (&r.post_id, &r.reactor_id));
    for (post_id, user_id) in comment_authors.chain(reactors) {
        engagers
            .entry(post_id.clone())
            .or_default()
            .insert(user_id.clone());
    }
}

/// 有効な期間の投稿の、削除されていないコメントと現在の RealMoji（`post_id` を指定するとその投稿だけ。段階2h）
pub(super) async fn load_interactions(
    db: &PgPool,
    post_id: Option<&str>,
) -> Result<(Vec<crate::comment_model::Comment>, Vec<crate::realmoji::RealMoji>), Error> {
    let comments = sqlx::query_as(
        r#"
   SELECT c.id, c.post_id, c.author_id, c.body, c.created_at, c.deleted_at FROM comments c
   JOIN posts p ON p.id = c.post_id JOIN posting_windows w ON w.id = p.posting_window_id AND w.ended_at IS NULL
   WHERE c.deleted_at IS NULL AND ($1::text IS NULL OR c.post_id = $1)
  "#,
    )
    .bind(post_id)
    .fetch_all(db)
    .await?;
    let realmojis = sqlx::query_as(
        r#"
   SELECT r.id, r.post_id, r.reactor_id, r.image_id, r.reaction_type, r.created_at, r.replaced_at, r.deleted_at FROM realmojis r
   JOIN posts p ON p.id = r.post_id JOIN posting_windows w ON w.id = p.posting_window_id AND w.ended_at IS NULL
   WHERE r.replaced_at IS NULL AND r.deleted_at IS NULL AND ($1::text IS NULL OR r.post_id = $1)
  "#,
    )
    .bind(post_id)
    .fetch_all(db)
    .await?;
    Ok((comments, realmojis))
}

