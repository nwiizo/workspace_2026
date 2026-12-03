use std::sync::Arc;

use axum::Extension;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::api_error::{Error, new_api_error};
use crate::bind::{Bind, Bindable, Binder};
use crate::relationship::FriendRequest;
use crate::response::json;
use crate::replica::relationship_ack::{self, RelationshipAck};
use crate::context::HandlerContext;
use crate::session::Session;
use crate::timefmt::rfc3339_nano;

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct CreateFriendRequestRequest {
    pub recipient_id: String,
}

impl Bindable for CreateFriendRequestRequest {}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateFriendRequestResponse {
    pub relation_id: String,
    pub status: String,
    #[serde(serialize_with = "rfc3339_nano")]
    pub updated_at: DateTime<Utc>,
}

pub async fn create_friend_request_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    Bind(input): Bind<CreateFriendRequestRequest>,
) -> Result<Response, Error> {
    let _total = crate::phase::FRIEND_REQUEST_TOTAL.timer();
    let actor = &session.user_id;
    // 判定と書き込みを DB の関数1回（自動コミット）で行う（architect-cc の S03-cc）。従来はトランザクションの中で約8往復し、
    // 飽和した asia1 で往復ごとにタスクの番を待つ間もロックを持ち続けていた（H03-cc、4日目に平均2秒）。
    // ロックの種類・順序と判定の順序（404→ブロック 409→友達 409→自分の保留 409→逆申請の承認／新規）は従来と同じ。
    if *actor == input.recipient_id || input.recipient_id.is_empty() {
        return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_relationship"));
    }
    let row: FriendRequestCall =
        sqlx::query_as("SELECT * FROM isureal_create_friend_request($1, $2, $3, $4)")
            .bind(actor)
            .bind(&input.recipient_id)
            .bind(crate::row_id::new_row_id())
            .bind(crate::row_id::new_row_id())
            .fetch_one(crate::post_api::general_write_db(&h.db))
            .await?;
    let request = row.into_request()?;
    // 逆向きの保留中の申請があれば、ここで友達が成立する（ccarch-N6）
    let friends = (request.status == "accepted").then_some((actor.as_str(), input.recipient_id.as_str()));
    respond(StatusCode::CREATED, request, friends).await
}

/// 友達が成立したとき（`friends`）だけ書いた事実でメモリを更新し、保留・却下・取り消しは友達・ブロックの関係が
/// 変わらないので読み直さない（4日目の友達申請の所要を縮める）
async fn respond(
    status: StatusCode,
    request: FriendRequest,
    friends: Option<(&str, &str)>,
) -> Result<Response, Error> {
    let ack = match friends {
        Some((a, b)) => crate::state::sync::after_friendship_created(a, b).await,
        None => Some(RelationshipAck::UNCHANGED),
    };
    let response = CreateFriendRequestResponse {
        relation_id: request.id,
        status: request.status,
        updated_at: request.updated_at,
    };
    Ok(relationship_ack::response(json(status, response)?, ack))
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct TransitionFriendRequestRequest {
    #[serde(skip)]
    pub request_id: String,
    #[serde(skip)]
    pub action: String,
}

impl Bindable for TransitionFriendRequestRequest {
    fn bind(&mut self, b: &Binder) -> Result<(), String> {
        b.param("requestId", &mut self.request_id)?;
        b.param("action", &mut self.action)
    }
}


pub async fn transition_friend_request_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    Bind(input): Bind<TransitionFriendRequestRequest>,
) -> Result<Response, Error> {
    let status = match input.action.as_str() {
        "accept" => "accepted",
        "reject" => "rejected",
        "cancel" => "cancelled",
        _ => {
            return Err(new_api_error(
                StatusCode::FORBIDDEN,
                "relationship_action_forbidden",
            ));
        }
    };
    let actor = &session.user_id;
    // 読み・権限・組のロック・読み直し・ブロック確認・友達の挿入・状態の更新を DB の関数1回で行う（S03-cc。往復 7〜8 → 1）
    let row: FriendRequestCall =
        sqlx::query_as("SELECT * FROM isureal_transition_friend_request($1, $2, $3, $4)")
            .bind(actor)
            .bind(&input.request_id)
            .bind(status)
            .bind(crate::row_id::new_row_id())
            .fetch_one(crate::post_api::general_write_db(&h.db))
            .await?;
    let request = row.into_request()?;
    // 承認は友達の成立を書いた事実でメモリへ
    let pair = (request.requester_id.clone(), request.recipient_id.clone());
    let friends = (status == "accepted").then_some((pair.0.as_str(), pair.1.as_str()));
    respond(StatusCode::OK, request, friends).await
}

/// 友達申請の関数（isureal_create_friend_request・isureal_transition_friend_request）の戻り行（S03-cc）
#[derive(sqlx::FromRow)]
struct FriendRequestCall {
    o_code: String,
    o_id: Option<String>,
    o_requester_id: Option<String>,
    o_recipient_id: Option<String>,
    o_status: Option<String>,
    o_created_at: Option<chrono::DateTime<chrono::Utc>>,
    o_updated_at: Option<chrono::DateTime<chrono::Utc>>,
}

impl FriendRequestCall {
    /// 関数の判定（not_found・conflict・forbidden）を従来と同じ応答に写し、ok なら書いた行を返す
    fn into_request(self) -> Result<FriendRequest, Error> {
        match self.o_code.as_str() {
            "not_found" => Err(new_api_error(StatusCode::NOT_FOUND, "relationship_not_found")),
            "conflict" => Err(new_api_error(StatusCode::CONFLICT, "relationship_conflict")),
            "forbidden" => Err(new_api_error(
                StatusCode::FORBIDDEN,
                "relationship_action_forbidden",
            )),
            _ => match (
                self.o_id,
                self.o_requester_id,
                self.o_recipient_id,
                self.o_status,
                self.o_created_at,
                self.o_updated_at,
            ) {
                (
                    Some(id),
                    Some(requester_id),
                    Some(recipient_id),
                    Some(status),
                    Some(created_at),
                    Some(updated_at),
                ) => Ok(FriendRequest {
                    id,
                    requester_id,
                    recipient_id,
                    status,
                    created_at,
                    updated_at,
                }),
                _ => Err(anyhow::anyhow!("friend request function returned an incomplete row").into()),
            },
        }
    }
}
