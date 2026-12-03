use super::*;
use std::sync::Arc;

use axum::Extension;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::api_error::{Error, new_api_error};
use crate::bind::{Bind, Bindable, Binder};
use crate::comment::{Comment, select_comments_with_author};
use crate::context::HandlerContext;
use crate::db::args;
use crate::post::{get_post_fast, post_permissions_on_pool};
use crate::relationship_list_api::RelationshipUserResponse;
use crate::relationship_list_api::new_relationship_user_response;
use crate::response::{json, no_content};
use crate::session::Session;
use crate::timefmt::rfc3339_nano;
use crate::user::{User, valid_user_text};

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct CreateCommentRequest {
    #[serde(skip)]
    pub post_id: String,
    pub body: String,
}

impl Bindable for CreateCommentRequest {
    fn bind(&mut self, b: &Binder) -> Result<(), String> {
        b.param("postId", &mut self.post_id)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateCommentResponse {
    pub id: String,
    pub author: RelationshipUserResponse,
    pub body: String,
    #[serde(serialize_with = "rfc3339_nano")]
    pub created_at: DateTime<Utc>,
}

pub fn new_comment_response(comment: &Comment, user: &User) -> CreateCommentResponse {
    CreateCommentResponse {
        id: comment.id.clone(),
        author: new_relationship_user_response(user),
        body: comment.body.clone(),
        created_at: comment.created_at,
    }
}

pub async fn create_comment_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    Bind(input): Bind<CreateCommentRequest>,
) -> Result<Response, Error> {
    if !valid_user_text(&input.body, 1, 1000) {
        return Err(new_api_error(
            StatusCode::BAD_REQUEST,
            "invalid_interaction",
        ));
    }
    let actor = &session.user_id;
    let post = match get_post_fast(&h.db, &input.post_id).await {
        Err(err) if err.is_no_rows() => {
            return Err(new_api_error(
                StatusCode::FORBIDDEN,
                "interaction_forbidden",
            ));
        }
        result => result?,
    };
    // 延長戦 F3：判定と書き込みを DB の関数 1 回（自動コミット）で行う（isureal_create_comment、F2 と同じ形）。
    let (comment, user) =
        create_with_function(crate::post_api::general_write_db(&h.db), actor, &post.id, &input.body).await?;
    // 書いた行でメモリを更新する（同じ投稿の一覧の DB の読み直しを投稿ごとのロックの下で順に待たない、ccarch-N18）。
    // ISUREAL_STATE_LANE があれば優先の実行系で（依頼 P、E923）
    crate::state::sync::after_comment_created(&comment).await;
    json(StatusCode::CREATED, new_comment_response(&comment, &user))
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct GetCommentsRequest {
    #[serde(skip)]
    pub post_id: String,
    #[serde(skip)]
    pub after_created_at: Option<DateTime<Utc>>,
    #[serde(skip)]
    pub after_id: String,
}

impl Bindable for GetCommentsRequest {
    fn bind(&mut self, b: &Binder) -> Result<(), String> {
        b.param("postId", &mut self.post_id)?;
        b.query("afterCreatedAt", &mut self.after_created_at)?;
        b.query("afterId", &mut self.after_id)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GetCommentsResponse {
    pub items: Vec<CreateCommentResponse>,
    pub has_more: bool,
}

pub async fn get_comments_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    Bind(input): Bind<GetCommentsRequest>,
) -> Result<Response, Error> {
    if input.after_created_at.is_none() != input.after_id.is_empty() {
        return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_pagination"));
    }
    let allowed = post_permissions_on_pool(&h.db, &session.user_id, &input.post_id)
        .await?
        .can_comment;
    if !allowed {
        return Err(new_api_error(
            StatusCode::FORBIDDEN,
            "interaction_forbidden",
        ));
    }
    // 有効な期間の投稿なら状態の持ち主のメモリで（段階2h。下の SQL と同じ条件・並び・件数）。
    // perf-2：応答の項目をロックの中で直接作る（Comment と User を複製しない）
    let cached = crate::state::owner().and_then(|state| {
        state.post_comments_with(
            &input.post_id,
            input.after_created_at,
            &input.after_id,
            new_comment_response,
        )
    });
    let mut items = match cached {
        Some(items) => items,
        None => {
            crate::replica::guard_read_sql_fallback()?;
            select_comments_with_author(
                &h.db,
                "AND c.post_id=$1 AND ($2::timestamptz IS NULL OR (c.created_at,c.id)>($2,$3)) ORDER BY c.created_at,c.id LIMIT 51",
                args![&input.post_id, input.after_created_at, &input.after_id],
            )
            .await?
            .iter()
            .map(|comment| new_comment_response(&comment.comment, &comment.author))
            .collect()
        }
    };
    let has_more = items.len() > 50;
    if has_more {
        items.truncate(50);
    }
    json(StatusCode::OK, GetCommentsResponse { items, has_more })
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct DeleteCommentRequest {
    #[serde(skip)]
    pub comment_id: String,
}

impl Bindable for DeleteCommentRequest {
    fn bind(&mut self, b: &Binder) -> Result<(), String> {
        b.param("commentId", &mut self.comment_id)
    }
}

pub async fn delete_comment_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    Bind(input): Bind<DeleteCommentRequest>,
) -> Result<Response, Error> {
    let actor = &session.user_id;
    // 延長戦 F3：関数 1 往復（isureal_delete_comment）
    let row: crate::relationship::DeleteCall =
        sqlx::query_as("SELECT * FROM isureal_delete_comment($1, $2)")
            .bind(actor)
            .bind(&input.comment_id)
            .fetch_one(&h.db)
            .await?;
    let post_id = row.into_post_id()?;
    if let Some(state) = crate::state::owner() {
        // 投稿 ID は上で読んだ行から取る（元：refresh_engagement_of がコメント ID から投稿 ID を DB で引き直していた：refactor-R12）
        state.refresh_engagement(&post_id).await;
    }
    no_content(StatusCode::NO_CONTENT)
}

/// isureal_create_comment の戻り行（code：ok / not_found / forbidden）
#[derive(sqlx::FromRow)]
struct CreateCommentCall {
    o_code: String,
    o_id: Option<String>,
    o_post_id: Option<String>,
    o_author_id: Option<String>,
    o_body: Option<String>,
    o_created_at: Option<DateTime<Utc>>,
    o_deleted_at: Option<DateTime<Utc>>,
}

async fn create_with_function(
    db: &sqlx::PgPool,
    actor: &str,
    post_id: &str,
    body: &str,
) -> Result<(Comment, User), Error> {
    let row: CreateCommentCall =
        sqlx::query_as("SELECT * FROM isureal_create_comment($1, $2, $3, $4)")
            .bind(actor)
            .bind(post_id)
            .bind(crate::row_id::new_row_id())
            .bind(body)
            .fetch_one(db)
            .await?;
    check_call(&row.o_code, "interaction_not_found")?;
    let (Some(id), Some(post_id), Some(author_id), Some(body), Some(created_at)) =
        (row.o_id, row.o_post_id, row.o_author_id, row.o_body, row.o_created_at)
    else {
        return Err(incomplete("isureal_create_comment"));
    };
    let comment = Comment { id, post_id, author_id, body, created_at, deleted_at: row.o_deleted_at };
    Ok((comment, actor_user(db, actor).await?))
}
