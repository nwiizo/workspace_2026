use std::sync::Arc;

use axum::Extension;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde::Deserialize;

use crate::api_error::{Error, new_api_error};
use crate::bind::{Bind, Bindable, Binder};
use crate::context::HandlerContext;
use crate::relationship::{begin_relationship_tx, require_relationship_change};
use crate::response::no_content;
use crate::replica::relationship_ack;
use crate::session::Session;

/// 相手の利用者を `userId` で受ける要求（友達の解除・フォロー・解除・ブロック・解除で共通）
#[derive(Default, Deserialize)]
#[serde(default)]
pub struct TargetUserRequest {
    #[serde(skip)]
    pub user_id: String,
}

impl Bindable for TargetUserRequest {
    fn bind(&mut self, b: &Binder) -> Result<(), String> {
        b.param("userId", &mut self.user_id)
    }
}

pub async fn delete_friendship_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    Bind(input): Bind<TargetUserRequest>,
) -> Result<Response, Error> {
    let actor = session.user_id.as_str();
    delete_relationship_row(
        &h.db,
        actor,
        &input.user_id,
        "DELETE FROM friendships WHERE user_low_id=$1 AND user_high_id=$2",
        (actor.min(&input.user_id), actor.max(&input.user_id)),
        (StatusCode::CONFLICT, "relationship_conflict"),
    )
    .await
}

/// 友達の解除・ブロック解除の共通の流れ：2人の行ロックの下で1行を DELETE し、
/// 消えなければ `missing` のエラー、消えればコミットしてメモリを更新し 204 を返す。
async fn delete_relationship_row(
    db: &sqlx::PgPool,
    actor: &str,
    target: &str,
    sql: &str,
    binds: (&str, &str),
    missing: (StatusCode, &'static str),
) -> Result<Response, Error> {
    let mut tx = begin_relationship_tx(db, actor, target).await?;
    let result = sqlx::query(sql)
        .bind(binds.0)
        .bind(binds.1)
        .execute(&mut *tx)
        .await;
    require_relationship_change(result, missing.0, missing.1)?;
    tx.commit().await?;
    let ack = crate::state::sync::after_relationship_write(actor, target).await;
    Ok(relationship_ack::response(no_content(StatusCode::NO_CONTENT)?, ack))
}

/// isureal_follow／isureal_unfollow の戻り行（code：ok / not_found / conflict）
#[derive(sqlx::FromRow)]
struct RelationshipCall {
    o_code: String,
}

/// 延長戦 F6：フォロー・解除の判定と書き込みを関数 1 回（isureal_follow・isureal_unfollow）で行う。
/// 関数の判定は従来と同じ応答に写す（not_found→404 relationship_not_found、conflict→409 relationship_conflict）
async fn follow_with_function(
    h: &HandlerContext,
    actor: &str,
    target: &str,
    follow: bool,
) -> Result<Response, Error> {
    if actor == target || target.is_empty() {
        return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_relationship"));
    }
    let query = if follow {
        sqlx::query_as("SELECT * FROM isureal_follow($1, $2, $3)")
            .bind(actor)
            .bind(target)
            .bind(crate::row_id::new_row_id())
    } else {
        sqlx::query_as("SELECT * FROM isureal_unfollow($1, $2)")
            .bind(actor)
            .bind(target)
    };
    let row: RelationshipCall = query.fetch_one(&h.db).await?;
    match row.o_code.as_str() {
        "not_found" => return Err(new_api_error(StatusCode::NOT_FOUND, "relationship_not_found")),
        "conflict" => return Err(new_api_error(StatusCode::CONFLICT, "relationship_conflict")),
        _ => {}
    }
    let ack = crate::state::sync::after_relationship_write(actor, target).await;
    Ok(relationship_ack::response(no_content(StatusCode::NO_CONTENT)?, ack))
}

pub async fn follow_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    Bind(input): Bind<TargetUserRequest>,
) -> Result<Response, Error> {
    follow_with_function(&h, &session.user_id, &input.user_id, true).await
}

pub async fn unfollow_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    Bind(input): Bind<TargetUserRequest>,
) -> Result<Response, Error> {
    follow_with_function(&h, &session.user_id, &input.user_id, false).await
}

pub async fn block_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    Bind(input): Bind<TargetUserRequest>,
) -> Result<Response, Error> {
    let actor = session.user_id.as_str();
    let mut tx = begin_relationship_tx(&h.db, actor, &input.user_id).await?;
    let exists: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM block_relations WHERE blocker_id=$1 AND blocked_id=$2)",
    )
    .bind(actor)
    .bind(&input.user_id)
    .fetch_one(&mut *tx)
    .await?;
    if exists {
        return Err(new_api_error(StatusCode::CONFLICT, "relationship_conflict"));
    }
    sqlx::query("INSERT INTO block_relations (id, blocker_id, blocked_id) VALUES ($1,$2,$3)")
        .bind(crate::row_id::new_row_id())
        .bind(actor)
        .bind(&input.user_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM friendships WHERE user_low_id=$1 AND user_high_id=$2")
        .bind(actor.min(&input.user_id))
        .bind(actor.max(&input.user_id))
        .execute(&mut *tx)
        .await?;
    sqlx::query("DELETE FROM follows WHERE (follower_id=$1 AND followee_id=$2) OR (follower_id=$2 AND followee_id=$1)")
        .bind(actor)
        .bind(&input.user_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE friend_requests SET status='cancelled', updated_at=clock_timestamp() WHERE status='pending' AND ((requester_id=$1 AND recipient_id=$2) OR (requester_id=$2 AND recipient_id=$1))")
        .bind(actor)
        .bind(&input.user_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    let ack = crate::state::sync::after_relationship_write(actor, &input.user_id).await;
    Ok(relationship_ack::response(no_content(StatusCode::NO_CONTENT)?, ack))
}

pub async fn unblock_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    Bind(input): Bind<TargetUserRequest>,
) -> Result<Response, Error> {
    let actor = &session.user_id;
    delete_relationship_row(
        &h.db,
        actor,
        &input.user_id,
        "DELETE FROM block_relations WHERE blocker_id=$1 AND blocked_id=$2",
        (actor.as_str(), input.user_id.as_str()),
        (StatusCode::FORBIDDEN, "relationship_action_forbidden"),
    )
    .await
}
