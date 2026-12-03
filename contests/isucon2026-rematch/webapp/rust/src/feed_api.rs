use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::Extension;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::postgres::PgArguments;
use sqlx::{Arguments, PgPool};

use crate::api_error::{Error, new_api_error};
use crate::bind::{Bind, Bindable, Binder};
use crate::context::HandlerContext;
use crate::db::{args, in_placeholders};
use crate::post::{
    Friendship, Post, PostWithAuthor, ViewerContext, load_viewer_context, select_posts_with_author,
};
use crate::post_api::{CreatePostResponse, new_post_response};
use crate::response::json;
use crate::session::Session;

mod fragments;

static RANK_BEFORE_CLONE: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
    std::env::var("ISUREAL_FEED_RANK_BEFORE_CLONE").as_deref() == Ok("1")
});

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct GetFeedRequest {
    #[serde(skip)]
    pub feed: String,
    #[serde(skip)]
    pub before_score: Option<i64>,
    #[serde(skip)]
    pub before_posted_at: Option<DateTime<Utc>>,
    #[serde(skip)]
    pub before_id: String,
}

impl Bindable for GetFeedRequest {
    fn bind(&mut self, b: &Binder) -> Result<(), String> {
        b.param("feed", &mut self.feed)?;
        b.query("beforeScore", &mut self.before_score)?;
        b.query("beforePostedAt", &mut self.before_posted_at)?;
        b.query("beforeId", &mut self.before_id)
    }
}

#[derive(Serialize)]
pub struct FeedItemResponse {
    #[serde(flatten)]
    pub create_post_response: CreatePostResponse,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GetFeedResponse {
    pub items: Vec<FeedItemResponse>,
    pub has_more: bool,
}

pub async fn get_feed_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    Bind(input): Bind<GetFeedRequest>,
) -> Result<Response, Error> {
    match input.feed.as_str() {
        "friends" | "friends-of-friends" | "public" | "following" => {}
        _ => return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_post")),
    }
    if input.before_posted_at.is_none() != input.before_id.is_empty() {
        return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_pagination"));
    }
    let ranked = input.feed == "friends-of-friends";
    if ranked && input.before_score.is_none() != input.before_id.is_empty() {
        return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_pagination"));
    }
    // 状態の持ち主が有効なら文脈はメモリで作る（DB 接続も借りない）。friends・public では友達の友達を作らない（ccarch-N6 段階(2b)）
    let with_friends_of_friends = matches!(input.feed.as_str(), "friends-of-friends" | "following");
    let cached = crate::state::owner()
        .and_then(|state| state.viewer_context(&session.user_id, with_friends_of_friends));
    let loaded = match cached {
        Some(viewer) => Ok(viewer),
        None => {
            crate::replica::guard_read_sql_fallback()?;
            load_viewer_context(&mut *h.db.acquire().await?, &session.user_id).await
        }
    };
    let viewer = match loaded {
        Err(err) if err.is_no_rows() => {
            return json(
                StatusCode::OK,
                GetFeedResponse {
                    items: Vec::new(),
                    has_more: false,
                },
            );
        }
        result => result?,
    };
    if ranked && *RANK_BEFORE_CLONE && let Some(state) = crate::state::owner() {
        let before = input
            .before_score
            .zip(input.before_posted_at)
            .map(|(score, time)| (score, time, input.before_id.as_str()));
        let mut page = state.ranked_feed_page(&viewer, before);
        // Keep the existing sampled SQL audit for the selected candidates. The
        // score of an author is independent of which other authors are selected.
        if should_audit_scores(page.len()) {
            let refs = page.iter().map(|(post, _)| post).collect::<Vec<_>>();
            let scores = page
                .iter()
                .map(|(post, score)| (post.post.id.clone(), *score))
                .collect();
            audit_scores(&h.db, &viewer, &refs, &scores).await;
        }
        let has_more = page.len() > 50;
        page.truncate(50);
        return feed_json_response(
            page.iter().map(|(post, score)| (post, Some(*score))).collect(),
            has_more,
        );
    }
    let mut following = HashSet::new();
    if input.feed == "following" {
        // フォローは持ち主のメモリで答える（フォロー・解除・ブロックのコミット後に組単位で読み直す）
        match crate::state::owner() {
            Some(state) => following = state.followees(&viewer.user.id),
            None => {
                let followee_ids: Vec<String> =
                    sqlx::query_scalar("SELECT followee_id FROM follows WHERE follower_id = $1")
                        .bind(&viewer.user.id)
                        .fetch_all(&h.db)
                        .await?;
                following.extend(followee_ids);
            }
        }
    }
    let cached = crate::state::owner().and_then(|state| {
        state.feed_posts(
            &viewer,
            &input.feed,
            input.before_posted_at,
            &input.before_id,
        )
    });
    let posts = match cached {
        Some(posts) => posts,
        None => {
            crate::replica::guard_read_sql_fallback()?;
            select_feed_posts(&h.db, &viewer, &following, &input).await?
        }
    };
    let mut candidates = Vec::new();
    for post in &posts {
        if viewer.can_view(&post.post) && matches_feed(&viewer, &following, &post.post, &input.feed)
        {
            candidates.push(post);
        }
    }
    let mut scores = HashMap::new();
    if ranked {
        scores = match crate::state::owner() {
            Some(state) => {
                let scores = state.recommendation_scores(&viewer, &candidates);
                if should_audit_scores(candidates.len()) {
                    audit_scores(&h.db, &viewer, &candidates, &scores).await;
                }
                scores
            }
            None => recommendation_scores(&h.db, &viewer, &candidates).await?,
        };
        candidates.sort_by(|a, b| scores[&b.post.id].cmp(&scores[&a.post.id]));
    }
    let mut items = Vec::new();
    for post in candidates {
        let score = scores.get(&post.post.id).copied().unwrap_or_default();
        if ranked
            && let (Some(before_score), Some(before_posted_at)) =
                (input.before_score, input.before_posted_at)
            && !ranked_before(
                score,
                &post.post,
                before_score,
                before_posted_at,
                &input.before_id,
            )
        {
            continue;
        }
        items.push((post, ranked.then_some(score)));
        if items.len() == 51 {
            break;
        }
    }
    let has_more = items.len() > 50;
    if has_more {
        items.truncate(50);
    }
    if input.feed == "friends" {
        let windows: Vec<&str> =
            items.iter().map(|(post, _)| post.post.posting_window_id.as_str()).collect();
        let own = items.iter().any(|(post, _)| post.author.id == session.user_id);
        crate::qtrace::friends_feed(&session.user_id, items.len(), &windows, own);
    }
    feed_json_response(items, has_more)
}

fn feed_json_response(
    items: Vec<(&PostWithAuthor, Option<i64>)>,
    has_more: bool,
) -> Result<Response, Error> {
    if let Some(cache) = fragments::cache() {
        return cache.response(&items, has_more);
    }
    let items = items
        .into_iter()
        .map(|(post, score)| FeedItemResponse {
            create_post_response: new_post_response(&post.post, &post.author),
            score,
        })
        .collect();
    json(StatusCode::OK, GetFeedResponse { items, has_more })
}

async fn select_feed_posts(
    db: &PgPool,
    viewer: &ViewerContext,
    following: &HashSet<String>,
    input: &GetFeedRequest,
) -> Result<Vec<PostWithAuthor>, Error> {
    if input.feed == "friends-of-friends" {
        // Ranked pagination needs every candidate before scoring, including posts
        // older than the cursor. Only chronological feeds can be limited here.
        return select_posts_with_author(
            db,
            r#"
   AND p.author_id <> $1 AND w.ended_at IS NULL
   ORDER BY p.posted_at DESC, p.id DESC
  "#,
            args![&viewer.user.id],
        )
        .await;
    }
    if !viewer.has_posted_today {
        return Ok(Vec::new());
    }
    let blocked: Vec<&str> = viewer.blocked.iter().map(String::as_str).collect();
    let mut args = args![
        &viewer.user.id,
        input.before_posted_at,
        &input.before_id,
        &blocked
    ];
    if matches!(input.feed.as_str(), "friends" | "following") {
        let friends: Vec<&str> = viewer.friends.iter().map(String::as_str).collect();
        args.add(friends).map_err(|err| anyhow::anyhow!(err))?;
    }
    let scope = match input.feed.as_str() {
        "friends" => {
            "p.author_id = ANY($5::text[]) AND p.visibility IN ('public', 'friends', 'friends_of_friends')"
        }
        "public" => "p.visibility = 'public'",
        "following" => {
            let friends_of_friends: Vec<&str> = viewer
                .friends_of_friends
                .iter()
                .map(String::as_str)
                .collect();
            let followees: Vec<&str> = following.iter().map(String::as_str).collect();
            args.add(friends_of_friends)
                .map_err(|err| anyhow::anyhow!(err))?;
            args.add(followees).map_err(|err| anyhow::anyhow!(err))?;
            r#"p.author_id = ANY($7::text[]) AND (
     p.visibility = 'public'
     OR (p.visibility = 'friends' AND p.author_id = ANY($5::text[]))
     OR (p.visibility = 'friends_of_friends'
         AND (p.author_id = ANY($5::text[]) OR p.author_id = ANY($6::text[])))
   )"#
        }
        _ => return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_post")),
    };
    select_posts_with_author(
        db,
        &format!(
            r#"
   AND p.author_id <> $1 AND w.ended_at IS NULL
   AND ($2::timestamptz IS NULL OR (p.posted_at, p.id) < ($2, $3))
   AND NOT (p.author_id = ANY($4::text[]))
   AND ({scope})
   ORDER BY p.posted_at DESC, p.id DESC LIMIT 51
  "#
        ),
        args,
    )
    .await
}

fn ranked_before(
    score: i64,
    post: &Post,
    before_score: i64,
    before_posted_at: DateTime<Utc>,
    before_id: &str,
) -> bool {
    if score != before_score {
        return score < before_score;
    }
    if post.posted_at != before_posted_at {
        return post.posted_at < before_posted_at;
    }
    post.id.as_str() < before_id
}

async fn recommendation_scores(
    db: &PgPool,
    viewer: &ViewerContext,
    posts: &[&PostWithAuthor],
) -> Result<HashMap<String, i64>, Error> {
    let mut scores = HashMap::with_capacity(posts.len());
    if posts.is_empty() {
        return Ok(scores);
    }
    let author_ids: Vec<&String> = posts.iter().map(|post| &post.post.author_id).collect();
    let post_ids: Vec<&String> = posts.iter().map(|post| &post.post.id).collect();

    let query = format!(
        "SELECT user_low_id, user_high_id FROM friendships WHERE user_low_id IN ({}) OR user_high_id IN ({})",
        in_placeholders(1, author_ids.len()),
        in_placeholders(author_ids.len() + 1, author_ids.len())
    );
    let mut args = PgArguments::default();
    for id in author_ids.iter().chain(&author_ids) {
        args.add(*id).map_err(|err| anyhow::anyhow!(err))?;
    }
    let friendships: Vec<Friendship> = sqlx::query_as_with(&query, args).fetch_all(db).await?;
    let mut connections: HashMap<&str, i64> = HashMap::new();
    for friendship in &friendships {
        *connections.entry(&friendship.user_low_id).or_default() += viewer
            .mutual_friends
            .get(&friendship.user_high_id)
            .copied()
            .unwrap_or_default();
        *connections.entry(&friendship.user_high_id).or_default() += viewer
            .mutual_friends
            .get(&friendship.user_low_id)
            .copied()
            .unwrap_or_default();
    }

    let query = format!(
        r#"
  SELECT r.post_id, r.reactor_id AS user_id FROM realmojis r
  JOIN users u ON u.id = r.reactor_id AND u.status = 'active'
  WHERE r.post_id IN ({}) AND r.replaced_at IS NULL AND r.deleted_at IS NULL
  UNION
  SELECT c.post_id, c.author_id AS user_id FROM comments c
  JOIN users u ON u.id = c.author_id AND u.status = 'active'
  WHERE c.post_id IN ({}) AND c.deleted_at IS NULL
 "#,
        in_placeholders(1, post_ids.len()),
        in_placeholders(post_ids.len() + 1, post_ids.len())
    );
    let mut args = PgArguments::default();
    for id in post_ids.iter().chain(&post_ids) {
        args.add(*id).map_err(|err| anyhow::anyhow!(err))?;
    }
    let engagements: Vec<(String, String)> =
        sqlx::query_as_with(&query, args).fetch_all(db).await?;
    let mut friend_engagements: HashMap<&str, i64> = HashMap::new();
    for (post_id, user_id) in &engagements {
        if viewer.friends.contains(user_id) {
            *friend_engagements.entry(post_id).or_default() += 1;
        }
    }

    for post in posts {
        let engagement = friend_engagements
            .get(post.post.id.as_str())
            .copied()
            .unwrap_or_default();
        let mutual_friends = viewer
            .mutual_friends
            .get(&post.post.author_id)
            .copied()
            .unwrap_or_default();
        let connection = connections
            .get(post.post.author_id.as_str())
            .copied()
            .unwrap_or_default();
        scores.insert(
            post.post.id.clone(),
            10 * engagement + 3 * mutual_friends + connection.min(30),
        );
    }
    Ok(scores)
}

fn matches_feed(
    viewer: &ViewerContext,
    following: &HashSet<String>,
    post: &Post,
    feed: &str,
) -> bool {
    match feed {
        "public" => post.visibility == "public",
        "following" => following.contains(&post.author_id),
        "friends" => viewer.friends.contains(&post.author_id),
        "friends-of-friends" => {
            !viewer.friends.contains(&post.author_id)
                && viewer.friends_of_friends.contains(&post.author_id)
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests;

static AUDIT_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn should_audit_scores(candidate_count: usize) -> bool {
    static RATE: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| {
        std::env::var("ISUREAL_FOF_AUDIT")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(100)
    });
    *RATE != 0
        && candidate_count != 0
        && AUDIT_COUNTER
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            .is_multiple_of(*RATE)
}

/// 友達の友達フィードの推薦スコアの監査（ccarch、ベンチの「点数が 10 です（20 以上 20 以下…）」の切り分け用）。
/// `ISUREAL_FOF_AUDIT=N`（既定100、0で無効）のとき、N 回に1回、同じ候補で DB の式（リファレンスと同じ SQL）でも計算し、
/// 食い違えば投稿ごとの内訳（友達の反応・共通の友達・3歩の道）を warn で1行出す。応答はメモリの値のまま。
async fn audit_scores(
    db: &PgPool,
    viewer: &ViewerContext,
    candidates: &[&PostWithAuthor],
    memory: &HashMap<String, i64>,
) {
    let Ok(db_scores) = recommendation_scores(db, viewer, candidates).await else {
        return;
    };
    // main の依頼（E480・E487 の fof_score_mismatch はすべて memory < db）：DB を引いた後にメモリでも計算し直す。
    // 計算し直しが DB と一致すれば、メモリの点数を出してから DB を引くまでにコミットされた書き込み（時刻差）。
    // なお違えばメモリの取りこぼし。phase の fof_audit_timing・fof_audit_persistent で数え、取りこぼしだけ記録に出す
    let again = crate::state::owner().map(|state| state.recommendation_scores(viewer, candidates));
    for post in candidates {
        let (m, d) = (memory.get(&post.post.id), db_scores.get(&post.post.id));
        if m != d {
            let after = again.as_ref().and_then(|scores| scores.get(&post.post.id));
            if after == d {
                crate::phase::FOF_AUDIT_TIMING.record(std::time::Duration::ZERO);
                continue;
            }
            crate::phase::FOF_AUDIT_PERSISTENT.record(std::time::Duration::ZERO);
            crate::logger::warn(&format!(
                "fof_score_mismatch viewer={} post={} author={} memory={:?} memory_again={:?} db={:?} mutual={} friends={}",
                viewer.user.id,
                post.post.id,
                post.post.author_id,
                m,
                after,
                d,
                viewer
                    .mutual_friends
                    .get(&post.post.author_id)
                    .copied()
                    .unwrap_or_default(),
                viewer.friends.len()
            ));
        }
    }
}

#[cfg(test)]
pub(crate) async fn recommendation_scores_for_test(
    db: &PgPool,
    viewer: &ViewerContext,
    posts: &[&PostWithAuthor],
) -> Result<HashMap<String, i64>, Error> {
    recommendation_scores(db, viewer, posts).await
}
