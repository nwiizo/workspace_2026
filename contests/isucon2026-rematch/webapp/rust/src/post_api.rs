use std::sync::Arc;

use axum::Extension;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::api_error::{Error, new_api_error};
use crate::bind::{Bind, Bindable, Binder};
use crate::context::HandlerContext;
use crate::image_signature::signed_image_url;
use crate::post::{Post, PostLocation, get_post, get_post_with_author, load_viewer_context};
use crate::posting_window::get_posting_window;
use crate::response::{json, no_content};
use crate::session::Session;
use crate::state::owner;
use crate::timefmt::rfc3339_nano;
use crate::user::{User, get_user, valid_user_text};
use crate::user_api::profile_image_url;

mod author_response;
pub use author_response::ResponseAuthor;

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PostAuthorResponse {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub profile_image_url: Option<String>,
    pub bio: String,
    pub account_type: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatePostResponse {
    pub id: String,
    pub author: ResponseAuthor,
    pub posting_window_id: String,
    pub image_url: String,
    pub caption: String,
    pub visibility: String,
    pub location: PostLocation,
    #[serde(serialize_with = "rfc3339_nano")]
    pub posted_at: DateTime<Utc>,
    pub on_time: bool,
    pub late_seconds: i64,
}

mod create;
mod early_sign;
mod insert;
pub use create::{CreatePostRequest, create_post_handler};
pub use early_sign::{EarlySign, early_post_sign};
use early_sign::wait_pending_signature;
use insert::*;

pub fn new_post_response(post: &Post, user: &User) -> CreatePostResponse {
    post_response(post, user, post_author_response(user, profile_image_url(user)).into())
}

/// Feed fragments use one expiry for both URLs and the cache key, including at
/// an expiry boundary. Authorization and current Post/User lookup precede this.
pub(crate) fn new_post_response_at_exp(post: &Post, user: &User, exp: i64) -> CreatePostResponse {
    let profile = user
        .profile_image_id
        .as_ref()
        .map(|id| crate::image_signature::signed_image_url_at_exp(&user.image_key, id, exp));
    post_response_at_exp(post, user, post_author_response(user, profile).into(), exp)
}

/// 同じ作者の履歴を組み立てる間だけ、作者の文字列・プロフィールURL・JSONを共有する。
/// 呼び出し元が取得した現行 User を使い、要求をまたいで認可・利用者情報を保存しない。
pub(crate) struct PostResponseBuilder<'a> {
    user: &'a User,
    share_author: bool,
    author: std::cell::OnceCell<ResponseAuthor>,
}

impl<'a> PostResponseBuilder<'a> {
    pub(crate) fn new(user: &'a User, post_count: usize) -> Self {
        Self {
            user,
            share_author: post_count > 1,
            author: std::cell::OnceCell::new(),
        }
    }

    pub(crate) fn build(&self, post: &Post) -> CreatePostResponse {
        post_response(post, self.user, self.author())
    }

    fn author(&self) -> ResponseAuthor {
        // 空の履歴では作者の文字列もプロフィール画像の署名も作らない。
        if !self.share_author {
            // 日別の1件だけなら、共有の確保もJSONの作り置きもしない。
            return post_author_response(self.user, profile_image_url(self.user)).into();
        }
        self.author.get_or_init(|| {
            ResponseAuthor::cached(post_author_response(self.user, profile_image_url(self.user)))
        }).clone()
    }

    pub(crate) fn build_owned(&self, post: Post) -> CreatePostResponse {
        // pack から作った Post はこの応答で使い切るので、文字列を再確保せず渡す。
        CreatePostResponse {
            id: post.id,
            author: self.author(),
            posting_window_id: post.posting_window_id,
            image_url: signed_image_url(&self.user.image_key, &post.image_id),
            caption: post.caption,
            visibility: post.visibility,
            location: post.post_location,
            posted_at: post.posted_at,
            on_time: post.posted_at <= post.on_time_deadline,
            late_seconds: (post.posted_at - post.on_time_deadline).num_seconds().max(0),
        }
    }
}

fn post_author_response(user: &User, profile_url: Option<String>) -> PostAuthorResponse {
    PostAuthorResponse {
        id: user.id.clone(),
        username: user.username.clone(),
        display_name: user.display_name.clone(),
        profile_image_url: profile_url,
        bio: user.bio.clone(),
        account_type: user.account_type.clone(),
    }
}

fn post_response(post: &Post, user: &User, author: ResponseAuthor) -> CreatePostResponse {
    post_response_at_exp(
        post,
        user,
        author,
        crate::image_signature::image_exp_at(Utc::now().timestamp()),
    )
}

fn post_response_at_exp(
    post: &Post,
    user: &User,
    author: ResponseAuthor,
    exp: i64,
) -> CreatePostResponse {
    let mut response = CreatePostResponse {
        id: post.id.clone(),
        author,
        posting_window_id: post.posting_window_id.clone(),
        image_url: crate::image_signature::signed_image_url_at_exp(
            &user.image_key,
            &post.image_id,
            exp,
        ),
        caption: post.caption.clone(),
        visibility: post.visibility.clone(),
        location: post.post_location.clone(),
        posted_at: post.posted_at,
        on_time: post.posted_at <= post.on_time_deadline,
        late_seconds: 0,
    };
    if !response.on_time {
        response.late_seconds = (post.posted_at - post.on_time_deadline).num_seconds();
    }
    response
}

pub type GetMyCurrentPostResponse = CreatePostResponse;

#[cfg(test)]
mod response_tests;

pub async fn get_my_current_post_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
) -> Result<Response, Error> {
    let user_id = &session.user_id;
    // 状態の持ち主で決められるならメモリで答える（ccarch-N6 段階(2e)。下の SQL と同じ結果）
    if let Some(state) = owner()
        && let Some(current) = state.my_current_post(user_id)
        && let Some(user) = state.user(user_id)
    {
        return match current {
            None => Err(new_api_error(StatusCode::NOT_FOUND, "post_not_found")),
            Some(post) => json(StatusCode::OK, new_post_response(&post, &user)),
        };
    }
    crate::replica::guard_read_sql_fallback()?;
    let post_id: Option<String> = sqlx::query_scalar(
        r#"
   SELECT p.id FROM posts p
   JOIN posting_windows w ON w.id = p.posting_window_id
   JOIN users u ON u.id = p.author_id
   JOIN posting_windows current ON current.region = u.region AND current.ended_at IS NULL
                              AND current.local_date = w.local_date
   WHERE p.author_id = $1 AND p.deleted_at IS NULL
  "#,
    )
    .bind(user_id)
    .fetch_optional(&h.db)
    .await?;
    let Some(post_id) = post_id else {
        return Err(new_api_error(StatusCode::NOT_FOUND, "post_not_found"));
    };
    let post = match get_post(&h.db, &post_id).await {
        Err(err) if err.is_no_rows() => {
            return Err(new_api_error(StatusCode::NOT_FOUND, "post_not_found"));
        }
        result => result?,
    };
    let user = crate::state::sync::get_user_fast(&h.db, user_id).await?;
    let response: GetMyCurrentPostResponse = new_post_response(&post, &user);
    json(StatusCode::OK, response)
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct GetPostRequest {
    #[serde(skip)]
    pub post_id: String,
}

impl Bindable for GetPostRequest {
    fn bind(&mut self, b: &Binder) -> Result<(), String> {
        b.param("postId", &mut self.post_id)
    }
}

pub type GetPostResponse = CreatePostResponse;

pub async fn get_post_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    Bind(input): Bind<GetPostRequest>,
) -> Result<Response, Error> {
    // 有効な期間の投稿ならメモリで答える（ccarch-N6 段階(2c)。判定は下と同じ can_view。
    // 閲覧者の友達の友達の集合は作らず投稿者1人について引く：refactor-R8）
    if let Some(state) = owner()
        && let Some(post) = state.active_post_with_author(&input.post_id)
        && let Some(permissions) = state.permissions_for(&session.user_id, &post.post)
    {
        if !permissions.can_view {
            return Err(new_api_error(StatusCode::NOT_FOUND, "post_not_found"));
        }
        return json(StatusCode::OK, new_post_response(&post.post, &post.author));
    }
    crate::replica::guard_read_sql_fallback()?;
    let post = match get_post_with_author(&h.db, &input.post_id).await {
        Err(err) if err.is_no_rows() => {
            return Err(new_api_error(StatusCode::NOT_FOUND, "post_not_found"));
        }
        result => result?,
    };
    let viewer = match load_viewer_context(&mut *h.db.acquire().await?, &session.user_id).await {
        Err(err) if err.is_no_rows() => None,
        result => Some(result?),
    };
    if !viewer.is_some_and(|viewer| viewer.can_view(&post.post)) {
        return Err(new_api_error(StatusCode::NOT_FOUND, "post_not_found"));
    }
    let response: GetPostResponse = new_post_response(&post.post, &post.author);
    json(StatusCode::OK, response)
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct UpdatePostRequest {
    #[serde(skip)]
    pub post_id: String,
    pub caption: Option<String>,
    pub visibility: Option<String>,
}

impl Bindable for UpdatePostRequest {
    fn bind(&mut self, b: &Binder) -> Result<(), String> {
        b.param("postId", &mut self.post_id)
    }
}

pub type UpdatePostResponse = CreatePostResponse;

pub async fn update_post_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    Bind(input): Bind<UpdatePostRequest>,
) -> Result<Response, Error> {
    if input.caption.is_none() && input.visibility.is_none() {
        return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_post"));
    }
    if input
        .caption
        .as_ref()
        .is_some_and(|caption| !valid_user_text(caption, 0, 1000))
    {
        return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_post"));
    }
    if let Some(visibility) = &input.visibility {
        match visibility.as_str() {
            "friends" | "friends_of_friends" | "public" => {}
            _ => return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_post")),
        }
    }
    let user_id = &session.user_id;
    let mut tx = h.db.begin().await?;
    let _locked_user_id: String =
        sqlx::query_scalar("SELECT id FROM users WHERE id = $1 FOR NO KEY UPDATE")
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
    let post = match get_post(&mut *tx, &input.post_id).await {
        Err(err) if err.is_no_rows() => {
            return Err(new_api_error(StatusCode::NOT_FOUND, "post_not_found"));
        }
        result => result?,
    };
    if post.author_id != *user_id {
        return Err(new_api_error(StatusCode::FORBIDDEN, "post_not_editable"));
    }
    let window = get_posting_window(&mut *tx, &post.posting_window_id).await?;
    if window.ended_at.is_some() {
        return Err(new_api_error(StatusCode::FORBIDDEN, "post_not_editable"));
    }
    if let Some(caption) = &input.caption {
        sqlx::query("UPDATE posts SET caption = $2 WHERE id = $1")
            .bind(&post.id)
            .bind(caption)
            .execute(&mut *tx)
            .await?;
    }
    if let Some(visibility) = &input.visibility {
        sqlx::query("UPDATE posts SET visibility = $2 WHERE id = $1")
            .bind(&post.id)
            .bind(visibility)
            .execute(&mut *tx)
            .await?;
    }
    let post = get_post(&mut *tx, &post.id).await?;
    let user = get_user(&mut *tx, user_id).await?;
    tx.commit().await?;
    crate::state::sync::after_post_write(user_id, &post.id).await;
    let response: UpdatePostResponse = new_post_response(&post, &user);
    json(StatusCode::OK, response)
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct DeletePostRequest {
    #[serde(skip)]
    pub post_id: String,
}

impl Bindable for DeletePostRequest {
    fn bind(&mut self, b: &Binder) -> Result<(), String> {
        b.param("postId", &mut self.post_id)
    }
}

pub async fn delete_post_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    Bind(input): Bind<DeletePostRequest>,
) -> Result<Response, Error> {
    let user_id = &session.user_id;
    let mut tx = h.db.begin().await?;
    let _locked_user_id: String =
        sqlx::query_scalar("SELECT id FROM users WHERE id = $1 FOR NO KEY UPDATE")
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await?;
    let post = match get_post(&mut *tx, &input.post_id).await {
        Err(err) if err.is_no_rows() => {
            return Err(new_api_error(StatusCode::NOT_FOUND, "post_not_found"));
        }
        result => result?,
    };
    if post.author_id != *user_id {
        return Err(new_api_error(StatusCode::FORBIDDEN, "post_not_editable"));
    }
    let window = get_posting_window(&mut *tx, &post.posting_window_id).await?;
    let deletions: i64 = sqlx::query_scalar(
        r#"
   SELECT count(*) FROM posts p JOIN posting_windows w ON w.id = p.posting_window_id
   WHERE p.author_id = $1 AND w.local_date = $2 AND p.deleted_at IS NOT NULL
  "#,
    )
    .bind(user_id)
    .bind(window.local_date)
    .fetch_one(&mut *tx)
    .await?;
    if deletions >= 2 {
        return Err(new_api_error(StatusCode::CONFLICT, "post_slot_unavailable"));
    }
    sqlx::query("UPDATE posts SET deleted_at = clock_timestamp() WHERE id = $1")
        .bind(&post.id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    crate::state::sync::after_post_deleted(&post.author_id, &post.id).await;
    no_content(StatusCode::NO_CONTENT)
}


/// 600k の段階 3：投稿の書き込み（持ち主の経路の関数 1 回）だけを専用のプールで行う（`ISUREAL_POST_DB_CONNS`、既定 0＝地域のプール）。
/// 最終日は asia のプールの空き 0 が約 25 秒続き、投稿の接続待ち（post_tx_begin）が 235〜320ms。友達申請・RealMoji・コメントなどと
/// 同じプールを取り合っているので、投稿を分けて最終日の投稿（GP）を先に通す。プールは最初の呼び出しで、地域のプールと同じ設定で作る
/// E508：欧米の待受は `ISUREAL_POST_DB_CONNS_EDGE` の別のプール（`crate::server::SidePools`）
static POST_DB: crate::server::SidePools =
    crate::server::SidePools::new("ISUREAL_POST_DB_CONNS", "post");

fn post_db<'a>(db: &'a sqlx::PgPool, region: &str) -> &'a sqlx::PgPool {
    // E537：欧米の投稿は、別のプールが尽きたら asia の側の空きを借りる（`ISUREAL_POST_EDGE_LEND_MIN`、既定 0＝借りない）
    static EDGE_LEND_MIN: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| {
        std::env::var("ISUREAL_POST_EDGE_LEND_MIN")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0)
    });
    POST_DB.pick_lending(db, region, *EDGE_LEND_MIN)
}

/// ADV-D2（advisor、maintainer 14:15 の依頼 4 の後）：一般の書き込み（友達申請・承認・コメント・RealMoji）が使うプール。
/// `ISUREAL_POOL_LEND_MIN`（既定 0＝貸さない）。地域のプールが上限まで開いて空きが無く、投稿の専用プールの空きがこの本数より
/// 多いときだけ投稿のプールを使う（接続の合計 C は増えない。投稿の側にはこの本数が常に残る）。処理中の接続は取り上げず、
/// 返却・キャンセルはどちらのプールも従来どおり。E443 では asia の空き 0 の 81 秒のうち 64 秒で投稿のプールに 4 本以上の空き。
pub(crate) fn general_write_db(db: &sqlx::PgPool) -> &sqlx::PgPool {
    static LEND_MIN: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| {
        std::env::var("ISUREAL_POOL_LEND_MIN")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0)
    });
    if *LEND_MIN == 0
        || db.num_idle() > 0
        || db.size() < db.options().get_max_connections()
    {
        return db;
    }
    match POST_DB.main() {
        Some(post) if post.num_idle() > *LEND_MIN => {
            crate::phase::POOL_LEND.record(std::time::Duration::ZERO);
            post
        }
        _ => db,
    }
}
