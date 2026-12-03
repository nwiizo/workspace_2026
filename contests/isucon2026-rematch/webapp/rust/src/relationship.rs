use axum::http::StatusCode;
use chrono::{DateTime, Utc};
use sqlx::postgres::PgQueryResult;
use sqlx::{Executor, PgConnection, PgPool, Postgres, Transaction};

use crate::api_error::{Error, new_api_error};

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct FriendRequest {
    pub id: String,
    pub requester_id: String,
    pub recipient_id: String,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

pub async fn get_friend_request<'c>(
    db: impl Executor<'c, Database = Postgres>,
    id: &str,
) -> Result<FriendRequest, Error> {
    let request = sqlx::query_as("SELECT id, requester_id, recipient_id, status, created_at, updated_at FROM friend_requests WHERE id=$1")
        .bind(id)
        .fetch_one(db)
        .await?;
    Ok(request)
}

pub async fn begin_relationship_tx(
    db: &PgPool,
    actor: &str,
    target: &str,
) -> Result<Transaction<'static, Postgres>, Error> {
    if actor == target || target.is_empty() {
        return Err(new_api_error(
            StatusCode::BAD_REQUEST,
            "invalid_relationship",
        ));
    }
    let mut tx = db.begin().await?;
    let (low, high) = (actor.min(target), actor.max(target));
    // 同じ2人の関係の操作は組の勧告ロックで直列化し、2人の行は FOR SHARE で取る（状態の確認と、退会など
    // 利用者の行の更新との排他）。行の FOR NO KEY UPDATE では、同じ人気の利用者への友達申請・承認どうしが
    // 1件ずつ順に待っていた（4日目に集中、research R3）。勧告ロックを先に、行は ID の昇順で取るので待ちは循環しない。
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1), hashtext($2))")
        .bind(low)
        .bind(high)
        .execute(&mut *tx)
        .await?;
    for id in [low, high] {
        let locked_id: Option<String> =
            sqlx::query_scalar("SELECT id FROM users WHERE id=$1 AND status='active' FOR SHARE")
                .bind(id)
                .fetch_optional(&mut *tx)
                .await?;
        if locked_id.is_none() {
            return Err(new_api_error(
                StatusCode::NOT_FOUND,
                "relationship_not_found",
            ));
        }
    }
    Ok(tx)
}

/// コメント・RealMoji の作成用：行為者の行は FOR NO KEY UPDATE、相手（投稿者）の行は FOR SHARE で取る。
/// 相手の状態の変更や関係の操作（どちらも FOR NO KEY UPDATE か UPDATE）とは従来どおり排他になり、
/// 同じ投稿者への反応どうしは並行する（research R3：人気の投稿者の行で1件ずつ順に待っていた）。
/// 取る順序は ID の昇順（関係の操作と同じ）なので、待ちは循環しない。
pub async fn begin_interaction_tx(
    db: &PgPool,
    actor: &str,
    author: &str,
) -> Result<Transaction<'static, Postgres>, Error> {
    if actor == author || author.is_empty() {
        return Err(new_api_error(
            StatusCode::BAD_REQUEST,
            "invalid_relationship",
        ));
    }
    let mut tx = db.begin().await?;
    for id in [actor.min(author), actor.max(author)] {
        let sql = if id == actor {
            "SELECT id FROM users WHERE id=$1 AND status='active' FOR NO KEY UPDATE"
        } else {
            "SELECT id FROM users WHERE id=$1 AND status='active' FOR SHARE"
        };
        let locked_id: Option<String> = sqlx::query_scalar(sql)
            .bind(id)
            .fetch_optional(&mut *tx)
            .await?;
        if locked_id.is_none() {
            return Err(new_api_error(
                StatusCode::NOT_FOUND,
                "relationship_not_found",
            ));
        }
    }
    Ok(tx)
}

pub async fn is_blocked<'c>(
    db: impl Executor<'c, Database = Postgres>,
    actor: &str,
    target: &str,
) -> Result<bool, Error> {
    let blocked = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM block_relations WHERE (blocker_id=$1 AND blocked_id=$2) OR (blocker_id=$2 AND blocked_id=$1))")
        .bind(actor)
        .bind(target)
        .fetch_one(db)
        .await?;
    Ok(blocked)
}

pub async fn insert_friendship(
    tx: &mut PgConnection,
    request: &FriendRequest,
) -> Result<(), Error> {
    sqlx::query("INSERT INTO friendships (id, user_low_id, user_high_id, source_request_id) VALUES ($1,$2,$3,$4)")
        .bind(crate::row_id::new_row_id())
        .bind(request.requester_id.as_str().min(&request.recipient_id))
        .bind(request.requester_id.as_str().max(&request.recipient_id))
        .bind(&request.id)
        .execute(tx)
        .await?;
    Ok(())
}

pub fn require_relationship_change(
    result: Result<PgQueryResult, sqlx::Error>,
    status: StatusCode,
    code: &'static str,
) -> Result<(), Error> {
    let count = result?.rows_affected();
    if count == 0 {
        return Err(new_api_error(status, code));
    }
    Ok(())
}

/// isureal_delete_comment／isureal_delete_realmoji の戻り行（code：ok / not_found / forbidden、ok なら投稿 ID）
#[derive(sqlx::FromRow)]
pub(crate) struct DeleteCall {
    o_code: String,
    o_post_id: Option<String>,
}

impl DeleteCall {
    pub(crate) fn into_post_id(self) -> Result<String, Error> {
        match self.o_code.as_str() {
            "not_found" => Err(new_api_error(
                StatusCode::NOT_FOUND,
                "interaction_not_found",
            )),
            "forbidden" => Err(new_api_error(
                StatusCode::FORBIDDEN,
                "interaction_forbidden",
            )),
            _ => self
                .o_post_id
                .ok_or_else(|| anyhow::anyhow!("delete function returned no post id").into()),
        }
    }
}
