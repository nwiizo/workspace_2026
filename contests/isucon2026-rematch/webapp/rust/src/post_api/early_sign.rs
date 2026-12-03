//! 投稿の先回りの署名：見出しの時点で画像の署名を頼み、応答を作る前にその計算を待つ
use super::*;
use crate::jpeg;

/// 見出しの時点で署名を頼んだ投稿の画像 ID（`early_post_sign` が request の extension に入れる）
#[derive(Clone)]
pub struct EarlySign(pub String);

/// 依頼 R(a)：本文（約 400KB）を受け取り終える前に、画像 ID を決めて署名を遠隔へ頼む（往復の長い送り先でも応答までに届く）。
/// 遠隔の送り先が無い・利用者の鍵がメモリに無い・受け口が本体を抜いた投稿（EB）は何もしない。
/// `ISUREAL_SIGN_EARLY=1` のときだけ。届かなければ従来どおり手元で計算する（結果は同じ）
pub async fn early_post_sign(
    mut request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var("ISUREAL_SIGN_EARLY").as_deref() == Ok("1"));
    if *ON && !request.headers().contains_key(crate::edge_body::BODY_HEADER) {
        let request_sign = request
            .extensions()
            .get::<Session>()
            .and_then(|session| owner()?.user(&session.user_id))
            .and_then(|user| crate::image_signature::image_signing_key(&user.secret_key_hash).ok())
            .map(|key| jpeg::SignRequest {
                key,
                image_id: crate::row_id::new_row_id(),
                exp: crate::image_signature::image_exp_at(chrono::Utc::now().timestamp()),
            });
        if let Some(sign) = request_sign {
            let image_id = sign.image_id.clone();
            if jpeg::sign_offload(Some(sign)).is_none() {
                request.extensions_mut().insert(EarlySign(image_id));
            }
        }
    }
    next.run(request).await
}

/// 応答に載せる署名は、遠隔へ頼んだ分が届いていれば署名キャッシュから返り、まだなら手元で HMAC×1000 を計算する
/// （asia1 は SHA-NI が無い）。`ISUREAL_SIGN_WAIT_MS`（既定 0＝待たない）だけ、届くのを先に待つ。届かなければ従来どおり
/// 手元で計算する（結果は同じ）。最終日は応答を遅らせない
static SIGN_WAIT: std::sync::LazyLock<std::time::Duration> = std::sync::LazyLock::new(|| {
    std::time::Duration::from_millis(
        std::env::var("ISUREAL_SIGN_WAIT_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0),
    )
});

pub(super) async fn wait_pending_signature(image_id: &str) {
    let cap = *SIGN_WAIT;
    if cap.is_zero()
        || !crate::image_signature::is_sign_pending(image_id)
        || crate::posting_window_api::final_day_now()
    {
        return;
    }
    crate::replica::request_stage("post_sign_wait");
    let started = std::time::Instant::now();
    while crate::image_signature::is_sign_pending(image_id) && started.elapsed() < cap {
        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
    }
}
