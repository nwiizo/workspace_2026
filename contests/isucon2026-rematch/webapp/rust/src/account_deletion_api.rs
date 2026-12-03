use std::sync::Arc;

use axum::Extension;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;

use crate::api_error::{Error, new_api_error};
use crate::response::no_content;
use crate::context::HandlerContext;
use crate::session::Session;

pub async fn delete_account_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
) -> Result<Response, Error> {
    let user_id = &session.user_id;
    let mut tx = h.db.begin().await?;
    let region: Option<String> = sqlx::query_scalar(
        "SELECT region FROM users WHERE id=$1 AND status='active' FOR NO KEY UPDATE",
    )
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?;
    let Some(region) = region else {
        return Err(new_api_error(StatusCode::NOT_FOUND, "account_not_found"));
    };
    // 退会はその地域の対象を変える。行ロックの後に、その地域の開始と待ち合わせる（共有ロック）。
    crate::admin_posting_window_api::lock_region_members(&mut tx, &[region.as_str()]).await?;
    sqlx::query("UPDATE users SET status='deleted', deleted_at=clock_timestamp(), updated_at=clock_timestamp() WHERE id=$1")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    sqlx::query("UPDATE login_sessions SET active=false, invalidated_at=clock_timestamp(), reason='account_deletion' WHERE user_id=$1 AND active=true")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    crate::state::sync::after_user_write(user_id).await;
    crate::state::sync::after_session_write(user_id).await;
    no_content(StatusCode::NO_CONTENT)
}
