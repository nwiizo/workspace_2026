//! 投稿への反応（コメント・RealMoji）の API。どちらも同じ閲覧可否・関数 1 回の書き込み・メモリの更新の形をとる
use axum::http::StatusCode;

use crate::api_error::{Error, new_api_error};
use crate::user::User;

pub mod comment;
pub mod realmoji;

/// 反応を書く DB の関数（isureal_create_comment・isureal_replace_realmoji）の判定を、従来と同じ応答に写す。
/// not_found は `not_found`（関数ごとに従来の名前）で 404、forbidden は 403
fn check_call(code: &str, not_found: &'static str) -> Result<(), Error> {
    match code {
        "not_found" => Err(new_api_error(StatusCode::NOT_FOUND, not_found)),
        "forbidden" => Err(new_api_error(StatusCode::FORBIDDEN, "interaction_forbidden")),
        _ => Ok(()),
    }
}

/// 関数が ok を返したのに行が欠けていた
fn incomplete(function: &str) -> Error {
    anyhow::anyhow!("{function} returned an incomplete row").into()
}

/// 応答に載せる利用者は自分（actor）。持ち主のメモリから読む（従来は行ロックの下で DB から読んでいた）
async fn actor_user(db: &sqlx::PgPool, actor: &str) -> Result<User, Error> {
    let mut user = crate::state::sync::get_user_fast(db, actor).await?;
    if user.image_key.is_empty() {
        user.set_image_key()?;
    }
    Ok(user)
}
