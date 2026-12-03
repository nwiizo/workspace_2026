//! 内部・認証・利用者・自分・管理の経路
use std::sync::Arc;

use axum::Router;
use axum::routing::{delete, get, patch, post, put};

use super::Layers;
use crate::context::HandlerContext;
use crate::user_api::{
    get_me_handler, login_handler, logout_handler, register_handler, update_me_handler,
};

#[rustfmt::skip]
pub(super) fn routes(l: &Layers) -> Router<Arc<HandlerContext>> {
    Router::new()
        .route("/_internal/state/changes", get(crate::replica::changes_handler))
        .route("/_internal/state/stream", get(crate::replica::stream_handler))
        .route("/_internal/state/ack", get(crate::replica::ack_handler))
        .route("/_internal/session/import", post(crate::replica::session_import_handler))
        .route("/api/initialize", post(crate::initialize::initialize_handler))
        .route("/api/auth/register", post(register_handler))
        .route("/api/auth/login", post(login_handler))
        .route("/api/auth/logout", l.signed_in(post(logout_handler)))
        .route("/api/users", l.user(get(crate::user_read_api::search_users_handler)))
        .route("/api/users/{userId}", l.user(get(crate::user_read_api::get_user_handler)))
        .route("/api/me/export", l.user(get(crate::export_api::export_posts_handler)))
        .route("/api/me", l.user(get(get_me_handler)))
        .route("/api/me", l.signed_in(patch(update_me_handler)))
        .route("/api/me/profile-image", l.signed_in(put(crate::profile_image_api::put_profile_image_handler).route_layer(axum::middleware::from_fn(crate::admission::profile_image))))
        .route("/api/me/profile-image", l.signed_in(delete(crate::profile_image_api::delete_profile_image_handler)))
        .route("/api/me/account-deletion", l.user(post(crate::account_deletion_api::delete_account_handler)))
        .route("/api/admin/auth/login", post(crate::admin_api::admin_login_handler))
        .route("/api/admin/auth/logout", l.admin(post(crate::admin_api::admin_logout_handler)))
        .route("/api/admin/users/{userId}/certification", l.admin(put(crate::admin_user_api::certify_user_handler)))
        .route("/api/admin/users/{userId}/certification", l.admin(delete(crate::admin_user_api::delete_user_certification_handler)))
        .route("/api/admin/posting-window", l.admin(post(crate::admin_posting_window_api::open_posting_window_handler)))
}
