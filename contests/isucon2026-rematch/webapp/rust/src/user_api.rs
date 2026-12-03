use std::sync::Arc;

use axum::Extension;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde::{Deserialize, Serialize};

use crate::api_error::{Error, new_api_error};
use crate::bind::{Bind, Bindable};
use crate::image_signature::signed_image_url;
use crate::response::json;
use crate::context::HandlerContext;
use crate::session::Session;
use crate::user::{USER_COLUMNS, User, valid_region, valid_user_text};

mod auth;
pub use auth::{login_handler, logout_handler, register_handler};
#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct RegisterRequest {
    pub username: String,
    pub display_name: String,
    pub region: String,
}

impl Bindable for RegisterRequest {}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisterResponse {
    pub secret_key: String,
    pub user: SessionUserResponse,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct LoginRequest {
    pub username: String,
    pub secret_key: String,
}

impl Bindable for LoginRequest {}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoginResponse {
    pub token: String,
    pub user: SessionUserResponse,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionUserResponse {
    pub id: String,
    pub username: String,
    pub display_name: String,
    pub bio: String,
    pub region: String,
    pub account_type: String,
    pub status: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GetMeResponse {
    #[serde(flatten)]
    pub session_user_response: SessionUserResponse,
    pub profile_image_url: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct UpdateMeRequest {
    pub display_name: Option<String>,
    pub bio: Option<String>,
    pub region: Option<String>,
}

impl Bindable for UpdateMeRequest {}

pub type UpdateMeResponse = GetMeResponse;

pub fn new_session_user_response(user: &User) -> SessionUserResponse {
    SessionUserResponse {
        id: user.id.clone(),
        username: user.username.clone(),
        display_name: user.display_name.clone(),
        bio: user.bio.clone(),
        region: user.region.clone(),
        account_type: user.account_type.clone(),
        status: user.status.clone(),
    }
}


/// プロフィール画像の署名付き URL（未設定なら None）。投稿・利用者の応答で投稿ごとに呼ばれるので、
/// 応答全体（`new_get_me_response`）を作らずに URL だけを作る（refactor-R6）
pub fn profile_image_url(user: &User) -> Option<String> {
    user.profile_image_id
        .as_ref()
        .map(|profile_image_id| signed_image_url(&user.image_key, profile_image_id))
}

pub fn new_get_me_response(user: &User) -> GetMeResponse {
    GetMeResponse {
        session_user_response: new_session_user_response(user),
        profile_image_url: profile_image_url(user),
    }
}


pub async fn get_me_handler(
    State(h): State<Arc<HandlerContext>>,
    session: Option<Extension<Session>>,
) -> Result<Response, Error> {
    let Some(Extension(session)) = session else {
        return Err(new_api_error(StatusCode::UNAUTHORIZED, "invalid_session"));
    };
    let user = match crate::state::sync::get_user_fast(&h.db, &session.user_id).await {
        Err(err) if err.is_no_rows() => {
            return Err(new_api_error(StatusCode::NOT_FOUND, "account_not_found"));
        }
        result => result?,
    };
    json(StatusCode::OK, new_get_me_response(&user))
}

pub async fn update_me_handler(
    State(h): State<Arc<HandlerContext>>,
    session: Option<Extension<Session>>,
    Bind(input): Bind<UpdateMeRequest>,
) -> Result<Response, Error> {
    let Some(Extension(session)) = session else {
        return Err(new_api_error(StatusCode::UNAUTHORIZED, "invalid_session"));
    };
    if (input.display_name.is_none() && input.bio.is_none() && input.region.is_none())
        || input
            .display_name
            .as_ref()
            .is_some_and(|display_name| !valid_user_text(display_name, 1, 100))
        || input
            .bio
            .as_ref()
            .is_some_and(|bio| !valid_user_text(bio, 0, 500))
        || input
            .region
            .as_ref()
            .is_some_and(|region| !valid_region(region))
    {
        return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_profile"));
    }
    // 指定された項目だけを1文で書き、書いた行を RETURNING で受け取る（元：項目ごとの UPDATE 最大3文＋get_user の読み直し。
    // 行ロック・地域の共有ロックを持つ間の往復を減らす：refactor-R17）。退会済みなら行が返らず、従来の get_user と同じ 404。
    // users.updated_at はどこからも読まれないので、項目ごとに付けていた時刻が1つになっても応答は変わらない。
    let sql = format!(
        "UPDATE users SET display_name = COALESCE($2, display_name), bio = COALESCE($3, bio), \
         region = COALESCE($4, region), updated_at = clock_timestamp() \
         WHERE id = $1 AND status = 'active' RETURNING {}",
        USER_COLUMNS.join(", ")
    );
    let update = sqlx::query_as::<_, User>(&sql)
        .bind(&session.user_id)
        .bind(&input.display_name)
        .bind(&input.bio)
        .bind(&input.region);
    let user: Option<User> = match &input.region {
        Some(region) => {
            let mut tx = h.db.begin().await?;
            // 地域の変更は移動元・移動先の対象を変える。行ロックを先に取り（投稿などの待ちは開始を止めない）、
            // 現在の地域を読んでから両方の地域の共有ロックを取る。
            let current: Option<String> =
                sqlx::query_scalar("SELECT region FROM users WHERE id = $1 FOR NO KEY UPDATE")
                    .bind(&session.user_id)
                    .fetch_optional(&mut *tx)
                    .await?;
            if let Some(current) = &current {
                if current != region {
                    crate::regional_session::pin_before_region_change(&session.user_id, current).await?;
                }
                crate::admin_posting_window_api::lock_region_members(
                    &mut tx,
                    &[current.as_str(), region.as_str()],
                )
                .await?;
            }
            let user = update.fetch_optional(&mut *tx).await?;
            if user.is_some() {
                tx.commit().await?;
            }
            user
        }
        // E519（E513 の asia1：PATCH /api/me 933 件・平均 1.72 秒）：地域を変えなければ 1 文の UPDATE だけなので、
        // トランザクションを張らずに実行する（BEGIN と COMMIT の asia2 への往復を省く。1 文の原子性は同じ）
        None => update.fetch_optional(&h.db).await?,
    };
    let Some(mut user) = user else {
        return Err(new_api_error(StatusCode::NOT_FOUND, "account_not_found"));
    };
    user.set_image_key()?;
    crate::state::sync::after_user_write(&session.user_id).await;
    let fresh = input.region.is_none()
        && crate::state::owner().is_some_and(|state| state.registered_in_run(&session.user_id));
    let response: UpdateMeResponse = new_get_me_response(&user);
    let mut response = json(StatusCode::OK, response)?;
    if fresh {
        crate::replica::mark_fresh_user_write(&mut response, user.region.clone());
    }
    Ok(response)
}
