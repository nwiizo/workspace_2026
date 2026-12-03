//! 拒否した要求の残りの本文を背景で読み捨てる。
//!
//! profile 画像の API（早期 400）と、その前段のミドルウェア（session の 401・IP BAN の 403）の両方が使う。
//! ミドルウェアが API のモジュールに依存して循環しないよう、ここに置く。
//!
//! 経緯：I4（E263）で直受け（asia1 の :80）だけ本文を読まずに閉じる扱いにしたが、得点の差は誤差の内で、
//! 一方で閉じた接続を前段（ベンチ側の経路）が再利用して EOF／503 がまれに出た（#52489・#52506・#52553）。
//! E323 で待受の種類によらず全部読み捨てる従来の扱いに戻した（本文つき POST/PUT/PATCH すべて、E308）。

use std::time::Duration;

use axum::body::BodyDataStream;
use axum::extract::Request;
use futures_util::StreamExt;

/// 早期400の後に残る本文を背景で読み捨てる上限時間（本文はnginxで最大32MiB）。
const REJECTED_TAIL_DRAIN: Duration = Duration::from_secs(30);

/// J1（ichyo 準優勝の「不正なアップロードは先頭で判断して即切断」）：宣言された本文がこの大きさを超える POST・PUT・PATCH を
/// 早めに拒否したら、応答に `Connection: close` を付け、残りは最大 [`LINGER_BYTES`]・[`LINGER_TIME`] だけ読んでから閉じる。
/// E548 の asia1 は不正な profile 画像 68 件（10〜31MB）＝2.1GB を全部読み捨てていた（受信全体 4.1GB の半分）。
/// I4（E263）の「閉じる」は `Connection: close` が無く、中継点が接続を再利用して EOF/503 になった（E301）ので、今回は付ける。
/// `ISUREAL_REJECT_CLOSE_BYTES`（既定 0＝無効＝従来どおり全部読み捨てる）。
static CLOSE_BYTES: std::sync::LazyLock<u64> = std::sync::LazyLock::new(|| {
    std::env::var("ISUREAL_REJECT_CLOSE_BYTES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
});
/// 閉じる前に読む上限（応答が相手に届く間だけ受け、RST で応答を失わせない。nginx の lingering close と同じ考え）。
const LINGER_BYTES: usize = 1 << 20;
const LINGER_TIME: Duration = Duration::from_secs(1);

fn declared_len(headers: &axum::http::HeaderMap) -> Option<u64> {
    headers
        .get(axum::http::header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

/// この要求を拒否したら閉じるか（宣言が threshold を超える。threshold 0 は無効）
fn closes_with(headers: &axum::http::HeaderMap, threshold: u64) -> bool {
    threshold > 0 && declared_len(headers).is_some_and(|len| len > threshold)
}

/// 本文つきの要求で、宣言が閾値を超えるか
fn is_big_upload(method: &axum::http::Method, headers: &axum::http::HeaderMap, threshold: u64) -> bool {
    use axum::http::Method;
    matches!(*method, Method::POST | Method::PUT | Method::PATCH) && closes_with(headers, threshold)
}

/// `ISUREAL_REJECT_CLOSE_BYTES` が正か。0（既定）なら close_rejected_uploads は素通り
pub fn closes_rejected_uploads() -> bool {
    *CLOSE_BYTES > 0
}

/// J1：拒否した大きいアップロードの応答に `Connection: close` を付ける（最も外側の層）。相手は接続を再利用しない
pub async fn close_rejected_uploads(
    req: Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let big = is_big_upload(req.method(), req.headers(), *CLOSE_BYTES);
    let mut response = next.run(req).await;
    if big && response.status().is_client_error() {
        response.headers_mut().insert(
            axum::http::header::CONNECTION,
            axum::http::HeaderValue::from_static("close"),
        );
    }
    response
}

/// 待受の種類。`server::start` が待受ごとに `Extension` で入れる（同じ Router を :80 と :8081/:8082 で共有するため）。
/// 読み捨ての扱いには使わなくなった（E323）が、待受を区別したい処理のために残す。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListenerKind {
    /// 利用者から直接受ける待受（X5 で asia1 の nginx を外した :80）。
    Direct,
    /// nginx・中継など、前段がある待受（:8080〜:8082。欧米の nginx は asia1 の :8081/:8082 へ中継する）。
    Proxied,
}

impl ListenerKind {
    /// 待受アドレスから決める。:80 を受けるのはアプリが前段のときだけ（nginx が前段なら nginx が :80 を持つ）。
    pub fn of_listen_address(address: &str) -> Self {
        match address.rsplit_once(':').and_then(|(_, port)| port.parse::<u16>().ok()) {
            Some(80) => Self::Direct,
            _ => Self::Proxied,
        }
    }
}

/// 拒否した後の残りの本文の扱い。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RejectedTail {
    /// 未読の本文を残したままhyperが接続を閉じると、受信バッファに残ったデータのためにRSTが出て、
    /// nginxが400を読む前に接続を失い502になる（#50964: uheader無しの502が2件、stream前の#50864にも5件）。
    /// 直受けでも、閉じた接続を前段が再利用して次の要求が EOF／503 になる（#52489・#52553）。
    /// 応答は待たせず、残りを保持せずに読み捨てて、接続を正常に終える。上限を超えたら従来どおり閉じる。
    Drain,
    /// J1：宣言が大きい本文。応答には `Connection: close` が付く（[`close_rejected_uploads`]）ので、少しだけ読んで閉じる
    Close,
}

impl RejectedTail {
    pub(crate) fn of_request(req: &Request) -> Self {
        Self::of_headers(req.headers(), *CLOSE_BYTES)
    }

    fn of_headers(headers: &axum::http::HeaderMap, threshold: u64) -> Self {
        if closes_with(headers, threshold) {
            Self::Close
        } else {
            Self::Drain
        }
    }
}

pub(crate) fn drain_rejected_tail(mut stream: BodyDataStream, tail: RejectedTail) {
    if tail == RejectedTail::Close {
        tokio::spawn(crate::census::tasks::track(&crate::census::tasks::DRAIN, async move {
            let _ = tokio::time::timeout(LINGER_TIME, async {
                let mut read = 0usize;
                while read < LINGER_BYTES {
                    match stream.next().await {
                        Some(Ok(chunk)) => read += chunk.len(),
                        _ => break,
                    }
                }
            })
            .await;
            // ここで stream を捨てる：hyper は `Connection: close` の応答の後で接続を閉じる
        }));
        return;
    }
    tokio::spawn(crate::census::tasks::track(
        &crate::census::tasks::DRAIN,
        async move {
            let _ = tokio::time::timeout(REJECTED_TAIL_DRAIN, async {
                while let Some(Ok(_)) = stream.next().await {}
            })
            .await;
        },
    ));
}

/// handlerより前（IP BAN 403・session 401）で返す本文つきの要求は、`req`をdropするとhyperは1回だけ読んで
/// 読み側を閉じ、RST→502（nginx 経由、#50987）や、前段が再利用した接続の次の要求が EOF（#52506 の
/// POST /api/posts/{id}/realmojis 403 が 67 件）になる。E308：本文を持つ POST・PUT・PATCH すべてで応答はそのまま返し、
/// 本文だけを読み捨てる。
pub fn drain_rejected_request(req: Request) {
    use axum::http::Method;
    if !matches!(*req.method(), Method::POST | Method::PUT | Method::PATCH) {
        return;
    }
    let tail = RejectedTail::of_request(&req);
    drain_rejected_tail(req.into_body().into_data_stream(), tail);
}

#[cfg(test)]
mod tests;
