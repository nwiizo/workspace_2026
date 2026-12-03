//! アプリ全体の層（アクセスログ・要求数・拒否した大きいアップロード・中継・完了まで走らせる・行動ログ・panic の回復・
//! IP BAN・複製の振り分け・重い読み取りの振り分け）と、未知の経路・メソッドの応答
use std::any::Any;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::{Next, from_fn, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use tower::ServiceBuilder;
use tower_http::catch_panic::CatchPanicLayer;

use crate::action_log::{ActionLog, action_log_middleware};
use crate::api_error::{Error, HttpError};
use crate::context::HandlerContext;
use crate::ip_ban::ip_ban_middleware;
use crate::lane::{BulkLane, bulk_dispatch};

pub(super) fn with_middleware(
    router: Router,
    handler_context: Arc<HandlerContext>,
    action_log: ActionLog,
    priority: Option<tokio::runtime::Handle>,
    replica: Option<Arc<crate::replica::Replica>>,
    lane: Option<Arc<BulkLane>>,
    prune_disabled: bool,
) -> Router {
    // from_fn は要求ごとに Future を確保するため、未使用の層だけを外す。
    // 状態は起動後に None→Some にならない。有効な層と認可・完了待ちは従来の順に残す。
    // E739：持ち主（asia1）は replica が None でも dispatch で複製の ACK の待ち・位置の見出し・journal の健全性を扱う
    let owner_journal =
        crate::state::replication::raw_owner().is_some_and(|state| state.journal().is_some());
    let use_replica = !prune_disabled || replica.is_some() || owner_journal;
    // N1′：持ち主の asia の待受だけ、成功の書き込みの応答を H まで保留する印を付ける（ISUREAL_N1_HOLD_MS、未設定なら付けない）
    let n1_hold = crate::replica::hold_for_listener(&handler_context.config.region, owner_journal);
    let use_bulk = !prune_disabled || lane.is_some();
    router.layer(
        ServiceBuilder::new()
            // X5（nginx を外す）：LTSV のアクセスログと経路の中継は nginx と同じく最も外側（未設定なら素通り）
            // 下の 4 層は未設定なら素通り。素通りの層も要求ごとに Future の確保と内側の層の複製をするので、prune なら外す
            .option_layer(
                (!prune_disabled || crate::frontend::access_log_enabled())
                    .then(|| from_fn(crate::frontend::access_log_middleware)),
            )
            // J1：拒否した大きいアップロードの応答に Connection: close（ISUREAL_REJECT_CLOSE_BYTES、未設定なら素通り）
            .option_layer(
                (!prune_disabled || crate::request_drain::closes_rejected_uploads())
                    .then(|| from_fn(crate::request_drain::close_rejected_uploads)),
            )
            .option_layer(
                (!prune_disabled || crate::frontend::relay_enabled())
                    .then(|| from_fn(crate::frontend::relay_middleware)),
            )
            .layer(from_fn_with_state(priority, run_to_completion))
            .layer(from_fn_with_state(action_log, action_log_middleware))
            .layer(CatchPanicLayer::custom(recover))
            .layer(from_fn_with_state(handler_context, ip_ban_middleware))
            .option_layer(n1_hold.map(axum::Extension))
            .option_layer(use_replica.then(|| from_fn_with_state(replica, crate::replica::dispatch)))
            .option_layer(use_bulk.then(|| from_fn_with_state(lane, bulk_dispatch))),
    )
}

pub async fn run_to_completion(
    State(priority): State<Option<tokio::runtime::Handle>>,
    req: Request,
    next: Next,
) -> Response {
    // 依頼 U(3)：`ISUREAL_GET_INLINE=1` なら、同じ実行系の GET・HEAD は spawn せず同じ task で処理する
    // （読みだけなので、接続が切れて途中で止まっても状態は変わらない。task の生成と join の費用を省く）
    static GET_INLINE: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var("ISUREAL_GET_INLINE").as_deref() == Ok("1"));
    if *GET_INLINE && priority.is_none() && matches!(*req.method(), Method::GET | Method::HEAD) {
        return next.run(req).await;
    }
    // E466：欧米の待受の要求は、優先度を上げた実行系で処理する（未設定なら従来どおり同じ実行系）
    // E945：優先の実行系を持たない待受（asia）の書き込みは、`ISUREAL_ASIA_WRITE_LANE=1` なら専用の実行系で
    let asia_lane = priority
        .is_none()
        .then(crate::lane::asia_write_lane)
        .flatten()
        .filter(|_| crate::lane::is_asia_lane_write(req.method(), req.uri().path()));
    let task = match (priority, asia_lane) {
        (Some(handle), _) => handle.spawn(crate::census::tasks::track(
            &crate::census::tasks::REQUEST_PRIORITY,
            next.run(req),
        )),
        (None, Some(lane)) => lane.spawn(crate::census::tasks::track(
            &crate::census::tasks::REQUEST_PRIORITY,
            next.run(req),
        )),
        (None, None) => tokio::spawn(crate::census::tasks::track(
            &crate::census::tasks::REQUEST_MAIN,
            next.run(req),
        )),
    };
    match task.await {
        Ok(response) => response,
        Err(err) => match err.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        },
    }
}

/// 未知の経路。X5：静的ファイル（ISUREAL_STATIC_DIR）が有効なら nginx の `try_files $uri /index.html` と同じく
/// `/api/`・`/_internal/`・`/_imgcache/` 以外を静的ファイルで返す。無効・対象外なら従来の 404
pub(super) async fn not_found_handler(req: Request) -> Response {
    match crate::frontend::static_response(&req) {
        Some(response) => response,
        None => Error::Http(HttpError::new(StatusCode::NOT_FOUND)).into_response(),
    }
}

pub(super) async fn method_not_allowed_handler() -> Error {
    Error::Http(HttpError::new(StatusCode::METHOD_NOT_ALLOWED))
}

fn recover(err: Box<dyn Any + Send + 'static>) -> Response {
    let message = if let Some(message) = err.downcast_ref::<String>() {
        message.clone()
    } else if let Some(message) = err.downcast_ref::<&str>() {
        message.to_string()
    } else {
        "panic".to_owned()
    };
    Error::Internal(anyhow::anyhow!("[PANIC RECOVER] {message}")).into_response()
}

#[cfg(test)]
#[path = "middleware_tests.rs"]
pub(super) mod tests;
