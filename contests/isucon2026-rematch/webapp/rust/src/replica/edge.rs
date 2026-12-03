//! 欧米の受け口（edge_post）と同じプロセスの複製がやり取りする部品：ACK の印・署名の鍵・成功応答の位置・画像の写し・
//! blob の GC の印
use axum::http::{HeaderMap, HeaderValue};
use sha2::Digest;
use std::time::Duration;
use subtle::ConstantTimeEq;

use super::*;

/// EA（investigator、E800 #53432：欧米の投稿は handler の後に持ち主が作者の地域の複製の ACK を待ち、平均 475ms。
/// long-poll では「次の poll 待ち＋batch＋/ack＋ACK の直列」≈2×RTT）：受け口（その地域の複製と同じプロセス）が
/// 201 の位置まで手元の複製が当てるのを待ってから利用者へ返す。持ち主は token と地域の印（`x-isureal-edge-ack`）を
/// `ISUREAL_EDGE_ACK_TRUST=1` のときだけ信じ、その地域の待ちを省く。投稿の待ちは元から非 strict（上限で成功を返す）なので、
/// 受け口も同じ上限で待つ。撤回はどちらかの行を外して deploy unit
pub(crate) const EDGE_ACK_HEADER: &str = "x-isureal-edge-ack";

static EDGE_ACK_TRUST: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var("ISUREAL_EDGE_ACK_TRUST").as_deref() == Ok("1"));

/// 持ち主：受け口が手元の複製で待つと印を付けた地域（信じない設定・token の不一致は None）
pub(super) fn edge_ack_region(headers: &HeaderMap) -> Option<String> {
    if !*EDGE_ACK_TRUST {
        return None;
    }
    let token = crate::edge_post::token()?;
    let (given, region) = headers.get(EDGE_ACK_HEADER)?.to_str().ok()?.split_once(';')?;
    (bool::from(given.as_bytes().ct_eq(token.as_bytes())) && !region.is_empty())
        .then(|| region.to_owned())
}

/// 受け口：手元の複製で待てるなら印（token;地域）。複製が無いプロセスは None（持ち主が従来どおり待つ）
pub(crate) fn edge_ack_mark(token: &str) -> Option<HeaderValue> {
    let replica = REPLICA.get()?;
    HeaderValue::from_str(&format!("{token};{}", replica.region)).ok()
}

/// 受け口（E869）：この要求の利用者と、その画像の署名の鍵。複製が知っている自分の地域のセッションだけ（履歴の複製は
/// 利用者の secret_key_hash を持つ）。引けなければ None（asia1 が従来どおり計算する）
pub(crate) fn edge_signing_key(headers: &HeaderMap) -> Option<(String, [u8; 32])> {
    let replica = REPLICA.get()?;
    let token = session_key(headers)?.strip_prefix("Bearer ")?.to_owned();
    let hash = hex::encode(sha2::Sha256::digest(token.as_bytes()));
    let session = replica.known_session(&hash).filter(|session| session.region == replica.region)?;
    let user = replica.state.user(&session.user_id)?;
    let key = crate::image_signature::image_signing_key_bytes(&user.secret_key_hash).ok()?;
    Some((session.user_id, key))
}

/// 受け口：持ち主の成功応答の位置まで手元の複製が当てるのを、REVOKE_WAIT まで待つ（届けば true）
pub(crate) async fn wait_edge_applied(response: &HeaderMap) -> bool {
    let (Some(replica), Some(target)) = (REPLICA.get(), response_cursor(response)) else {
        return true;
    };
    replica.wait_applied_cursor(&target, *REVOKE_WAIT).await
}

/// E734/E735：受け口の投稿を利用者ごとに覚えるキー（セッションのキー `Bearer …` と混ざらない）
pub(super) fn edge_user_key(user_id: &str) -> String {
    format!("user:{user_id}")
}

/// E734/E735：受け口（edge_post）が受けた持ち主の成功応答の位置を、同じプロセスの複製へ渡す（複製が無ければ何もしない）
pub(crate) fn remember_edge_write(request: &HeaderMap, response: &axum::http::response::Parts) {
    if !response.status.is_success() {
        return;
    }
    if let Some(replica) = REPLICA.get() {
        replica.remember_edge_write(request, &response.headers);
    }
}

/// N2：走行中の新しい画像の本体の写し（`ISUREAL_REPLICA_IMAGE_MB`、既定 0＝無効）。初回は持ち主へ中継し、200 の本体を
/// 覚える。超えたら最も長く使われていない本体から捨てる。可否は写しに持たず、毎回複製の状態で決める
/// E506：欧米の受け口（edge_post）が asia1 へ渡した投稿の画像の本体を、作成の 201 の後に写しへ入れる。返すかどうかは
/// `local_recent_image` が状態（投稿が見える・署名・BAN）で決めるので、ここでは大きさだけを見る（本体は作成後に変わらない）
pub(crate) fn remember_uploaded_image(image_id: &str, data: bytes::Bytes) {
    let mut recent = RECENT_IMAGES.lock().unwrap();
    if data.is_empty() || data.len() > recent.cap().min(RECENT_IMAGE_MAX_BYTES) {
        return;
    }
    recent.insert(image_id, data);
    crate::phase::REPLICA_IMAGE_REMEMBER.record(Duration::ZERO);
}

pub(crate) async fn edge_blob_gc_nonce() -> Option<String> {
    if !*crate::edge_body::GC_PROOF {
        return None;
    }
    REPLICA.get()?.progress.read().await.blob_gc_nonce.clone()
}
