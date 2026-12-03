//! 経路の表。アカウント（利用者・自分・管理・内部）と投稿（投稿・反応・関係・画像・通知）に分ける。
//! 同じパスは同じ表に置く（Router::merge は同じパスの重なりを許さない）
use std::sync::Arc;

use axum::Router;
use axum::middleware::from_fn_with_state;
use axum::routing::MethodRouter;

use crate::context::HandlerContext;

mod account;
mod content;

type Route = MethodRouter<Arc<HandlerContext>>;

/// 経路に付ける層（地域・セッション・管理のセッション）
struct Layers {
    context: Arc<HandlerContext>,
}

impl Layers {
    /// ログインが要る利用者の経路：地域を決めてからセッションを確かめる
    fn user(&self, route: Route) -> Route {
        self.signed_in(route.route_layer(from_fn_with_state(
            self.context.clone(),
            crate::region::region_middleware,
        )))
    }

    /// ログインが要る経路（地域の層なし）
    fn signed_in(&self, route: Route) -> Route {
        route.route_layer(from_fn_with_state(
            (self.context.clone(), true),
            crate::session::session_middleware,
        ))
    }

    /// 管理者のログインが要る経路
    fn admin(&self, route: Route) -> Route {
        route.route_layer(from_fn_with_state(
            (self.context.clone(), true),
            crate::admin_session::admin_session_middleware,
        ))
    }
}

pub(super) fn routes(handler_context: Arc<HandlerContext>) -> Router {
    let layers = Layers {
        context: handler_context.clone(),
    };
    account::routes(&layers)
        .merge(content::routes(&layers))
        .fallback(super::middleware::not_found_handler)
        .method_not_allowed_fallback(super::middleware::method_not_allowed_handler)
        .with_state(handler_context)
}
