//! 延長戦 4：欧米から来た投稿の JPEG を、受けた欧米のサーバー（europe1・america1）で検証してから asia1 へ送る。
//!
//! 投稿の本体は欧米の nginx に最初に届き、どのみち asia1 へ送られる。受け口で検証しても地域間の帯域は増えない
//! （asia1 から欧米へ検証を頼む方式は、本体の往復で帯域が足りず失敗した：E299）。欧米の CPU は idle 94〜100%、
//! asia1 は最終日に JPEG の手元検証で飽和している（jpeg_local_wait 200〜250ms）。
//!
//! - 受け口：`ISUREAL_EDGE_POST_LISTEN`（例 127.0.0.1:8095）で待ち受け、`ISUREAL_EDGE_POST_UPSTREAM`
//!   （例 http://192.168.1.10:8081）へ同じ要求を送る。nginx は `location = /api/posts` だけをここへ向ける。
//!   検証できた投稿にだけ `x-isureal-jpeg-edge: <token>;<画像の長さ>;<幅>;<高さ>` を付ける。
//!   不正・解析できない投稿は印を付けずにそのまま送り、asia1 が従来どおり判定する（応答と副作用は変わらない）。
//! - asia1：`ISUREAL_EDGE_JPEG_TRUST=1` のときだけ印を信じ、手元の検証を省く。token が一致し、
//!   画像の長さが同じときに限る。外から来た同名のヘッダーは受け口が必ず消す。
//! - token：`ISUREAL_EDGE_JPEG_TOKEN`（無ければ `ISUREAL_REPLICATION_TOKEN`）。どちらも無ければ受け口は開かず、
//!   asia1 も印を信じない。
//! - 判定の関数は asia1 と同じ（jpeg::validate_blocking）。撤回は nginx の location を外す（asia1 は印が来なければ従来どおり）。
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::LazyLock;

use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;
use subtle::ConstantTimeEq;

use crate::jpeg::Image;

pub(crate) const EDGE_HEADER: &str = "x-isureal-jpeg-edge";
/// nginx の client_max_body_size（32m）と同じ上限
const BODY_LIMIT: usize = 32 * 1024 * 1024;

static PUBLIC_EDGE: std::sync::OnceLock<std::sync::Arc<Edge>> = std::sync::OnceLock::new();

/// The direct public frontend reuses the same EB/EA handler and its permits.
/// If it is not configured, preserve nginx's backup route to the owner.
pub(crate) fn public_handler() -> Option<&'static Edge> {
    PUBLIC_EDGE.get().map(std::sync::Arc::as_ref)
}
const MAX_DIM: u16 = 4096;
/// E506：作成の応答（JSON）を読む上限
const RESPONSE_LIMIT: usize = 1024 * 1024;

static TOKEN: LazyLock<Option<String>> = LazyLock::new(|| {
    std::env::var("ISUREAL_EDGE_JPEG_TOKEN")
        .ok()
        .filter(|value| !value.is_empty())
        .or_else(|| {
            std::env::var("ISUREAL_REPLICATION_TOKEN")
                .ok()
                .filter(|value| !value.is_empty())
        })
});

static TRUST: LazyLock<bool> =
    LazyLock::new(|| std::env::var("ISUREAL_EDGE_JPEG_TRUST").as_deref() == Ok("1"));

/// E579（E575 の europe1：最終日の開始の 1〜2 秒後に始まった約 300 件の投稿が、地域間の帯域を全員で分け合って 5〜8 秒で一斉に
/// 終わり、199 件が GP の判定の後に終わった）：受け口から asia1 への転送の同時数を `ISUREAL_EDGE_POST_FORWARD_LIMIT`
/// （既定 0＝制限なし）に絞り、先着順（tokio の Semaphore は FIFO）に送る。帯域の合計は同じでも、先に受け取った投稿から
/// 判定の前に終わる。対象は検証できた投稿（印を付けたもの）だけ。撤回は行を外して deploy unit
static FORWARD_LIMIT: LazyLock<Option<tokio::sync::Semaphore>> = LazyLock::new(|| {
    std::env::var("ISUREAL_EDGE_POST_FORWARD_LIMIT")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|limit| *limit > 0)
        .map(tokio::sync::Semaphore::new)
});

/// EB2（investigator、E795 #53426：asia1 の `insert_ref_deferred` が書込のトランザクションと共有ロックを握ったまま、
/// 後送前の本体を受け口へ WAN で HEAD していた。post_blob_head 平均 147ms＝post_total_edge の 21%）：
/// `ISUREAL_EDGE_BODY_SHIP_EARLY=1` のとき、本体を手元へ同期して書いた直後に後送を始め、asia1 の HEAD を asia2（LAN）で済ませる。
/// 作られなかった投稿の本体が asia2 に残っても参照は無く、初期化の GC で消える（応答が不明なときの後送と同じ扱い）。
/// 撤回は行を外して deploy unit（既定は 201 の後に後送）
static SHIP_EARLY: LazyLock<bool> =
    LazyLock::new(|| std::env::var("ISUREAL_EDGE_BODY_SHIP_EARLY").as_deref() == Ok("1"));

/// EA（investigator、E800）：投稿の 201 を、手元の複製がその位置まで当ててから返す（持ち主は地域の ACK 待ちを省く）。
/// asia1 の `ISUREAL_EDGE_ACK_TRUST=1` と組で使う。撤回は行を外して deploy unit
static LOCAL_ACK: LazyLock<bool> =
    LazyLock::new(|| std::env::var("ISUREAL_EDGE_POST_LOCAL_ACK").as_deref() == Ok("1"));

/// E869（E861・E864：asia1 が新しい画像の署名を手元で 1 走行 2,600〜3,200 回計算し、最終盤の sha256_compress が 7〜8.5%）：
/// `ISUREAL_EDGE_POST_SIGN=1` の受け口（SHA-NI あり）は、EB で本体を抜く投稿の画像 ID が決まった所で、その利用者の署名
/// （応答に載せる exp の分）も計算して見出しで渡す。asia1 は `ISUREAL_EDGE_POST_SIGN_TRUST=1` のとき、印（EB と同じ token）・
/// 利用者・画像 ID・exp が自分の値と一致した署名だけを署名キャッシュへ入れる（遠隔への署名の依頼も省く）。一致しなければ従来どおり。
/// 撤回は両方の行を外して deploy unit
static SIGN: LazyLock<bool> =
    LazyLock::new(|| std::env::var("ISUREAL_EDGE_POST_SIGN").as_deref() == Ok("1"));
static SIGN_TRUST: LazyLock<bool> =
    LazyLock::new(|| std::env::var("ISUREAL_EDGE_POST_SIGN_TRUST").as_deref() == Ok("1"));

pub(crate) const SIGN_HEADER: &str = "x-isureal-edge-sig";

/// EB：受け口と asia1 が共有する token
pub(crate) fn token() -> Option<&'static str> {
    TOKEN.as_deref()
}

/// asia1：受け口が検証した寸法を返す。信じない設定・token の不一致・長さの不一致・形式の誤りは None（従来の検証へ）
pub(crate) fn trusted_dims(headers: &HeaderMap, image_len: usize) -> Option<Image> {
    if !*TRUST {
        return None;
    }
    let token = TOKEN.as_deref()?;
    parse_mark(headers.get(EDGE_HEADER)?.to_str().ok()?, token, image_len)
}

fn parse_mark(value: &str, token: &str, image_len: usize) -> Option<Image> {
    let mut parts = value.split(';');
    let given = parts.next()?;
    if !bool::from(given.as_bytes().ct_eq(token.as_bytes())) {
        return None;
    }
    let len: usize = parts.next()?.parse().ok()?;
    let width: u16 = parts.next()?.parse().ok()?;
    let height: u16 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || len != image_len {
        return None;
    }
    Some(Image { width, height })
}

/// asia1：受け口の署名を、利用者・画像 ID・exp が `sign` と一致し token が合うときだけ署名キャッシュへ入れる。入れたら true
pub(crate) fn prime_trusted_sign(
    headers: &HeaderMap,
    user_id: &str,
    sign: &crate::jpeg::SignRequest,
) -> bool {
    if !*SIGN_TRUST {
        return false;
    }
    let Some(token) = TOKEN.as_deref() else { return false };
    let Some(signature) = headers
        .get(SIGN_HEADER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| parse_sign(value, token, user_id, &sign.image_id, sign.exp))
    else {
        return false;
    };
    crate::image_signature::prime(&sign.key, &sign.image_id, sign.exp, signature);
    crate::phase::SIGN_EDGE_PRIMED.record(std::time::Duration::ZERO);
    true
}

fn parse_sign(value: &str, token: &str, user_id: &str, image_id: &str, exp: i64) -> Option<[u8; 32]> {
    use base64::Engine;
    let mut parts = value.split(';');
    if !bool::from(parts.next()?.as_bytes().ct_eq(token.as_bytes())) {
        return None;
    }
    if parts.next()? != user_id || parts.next()? != image_id || parts.next()?.parse::<i64>().ok()? != exp {
        return None;
    }
    let signature = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(signature)
        .ok()?
        .try_into()
        .ok()
}

fn sign_value(token: &str, user_id: &str, image_id: &str, exp: i64, signature: &[u8; 32]) -> Option<HeaderValue> {
    use base64::Engine;
    let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(signature);
    HeaderValue::from_str(&format!("{token};{user_id};{image_id};{exp};{signature}")).ok()
}

fn mark(token: &str, image_len: usize, image: &Image) -> Option<HeaderValue> {
    HeaderValue::from_str(&format!(
        "{token};{image_len};{};{}",
        image.width, image.height
    ))
    .ok()
}

/// 受け口を開く（`ISUREAL_EDGE_POST_LISTEN` と `ISUREAL_EDGE_POST_UPSTREAM` と token がそろったプロセスだけ、1回）
pub fn serve_from_env() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    let Some(addr) = std::env::var("ISUREAL_EDGE_POST_LISTEN")
        .ok()
        .and_then(|value| value.parse::<SocketAddr>().ok())
    else {
        return;
    };
    let Some(upstream) = std::env::var("ISUREAL_EDGE_POST_UPSTREAM")
        .ok()
        .map(|value| value.trim_end_matches('/').to_owned())
        .filter(|value| !value.is_empty())
    else {
        eprintln!("edge post: ISUREAL_EDGE_POST_UPSTREAM is not set; not serving");
        return;
    };
    let Some(token) = TOKEN.clone() else {
        eprintln!("edge post: no token; not serving");
        return;
    };
    STARTED.call_once(|| {
        crate::edge_body::start();
        let edge = std::sync::Arc::new(Edge {
            http: Client::builder(TokioExecutor::new())
                .pool_max_idle_per_host(256)
                .build_http(),
            upstream,
            token,
            permits: tokio::sync::Semaphore::new(
                std::env::var("ISUREAL_EDGE_JPEG_CONCURRENCY")
                    .ok()
                    .and_then(|value| value.parse().ok())
                    .unwrap_or_else(|| std::thread::available_parallelism().map_or(2, |n| n.get())),
            ),
        });
        let _ = PUBLIC_EDGE.set(edge.clone());
        tokio::spawn(async move {
            let listener = match tokio::net::TcpListener::bind(addr).await {
                Ok(listener) => listener,
                Err(err) => {
                    eprintln!("edge post: bind {addr} failed: {err}");
                    return;
                }
            };
            eprintln!("edge post: serving on {addr}");
            let app = axum::Router::new().fallback(move |req: Request| {
                let edge = edge.clone();
                async move { edge.handle(req).await }
            });
            if let Err(err) = axum::serve(listener, app).await {
                eprintln!("edge post: serve failed: {err}");
            }
        });
    });
}

pub(crate) struct Edge {
    http: Client<HttpConnector, Body>,
    upstream: String,
    token: String,
    permits: tokio::sync::Semaphore,
}

impl Edge {
    pub(crate) async fn handle(&self, req: Request) -> Response {
        let _total = crate::phase::EDGE_POST.timer();
        let (mut parts, body) = req.into_parts();
        // 外から来た印は必ず消す（受け口が検証したものだけを asia1 へ渡す）
        parts.headers.remove(EDGE_HEADER);
        parts.headers.remove(crate::edge_body::BODY_HEADER);
        parts.headers.remove(crate::edge_body::GC_HEADER);
        parts.headers.remove(SIGN_HEADER);
        parts.headers.remove(crate::replica::edge::EDGE_ACK_HEADER);
        crate::replica::strip_hop_headers(&mut parts.headers);
        let Ok(mut body) = to_bytes(body, BODY_LIMIT).await else {
            return StatusCode::PAYLOAD_TOO_LARGE.into_response();
        };
        let path = parts.uri.path_and_query().map_or("/", |p| p.as_str());
        let Ok(uri) = format!("{}{path}", self.upstream).parse::<Uri>() else {
            return StatusCode::BAD_GATEWAY.into_response();
        };
        let posting = parts.method == Method::POST && parts.uri.path() == "/api/posts";
        parts.uri = uri;
        parts.headers.remove(header::CONTENT_LENGTH);
        let local_ack = posting && *LOCAL_ACK && {
            match crate::replica::edge::edge_ack_mark(&self.token) {
                Some(value) => {
                    parts.headers.insert(crate::replica::edge::EDGE_ACK_HEADER, value);
                    true
                }
                None => false,
            }
        };
        let mut uploaded = None;
        // EB：本体を手元に同期して書き、本体を抜いて送る。asia1 が信じなければ（421）本体付きで送り直す
        let mut deferred: Option<(std::sync::Arc<crate::edge_body::Store>, String, Bytes, HeaderValue)> = None;
        if posting {
            let started = std::time::Instant::now();
            let verified = self.verify(&parts.headers, body.clone()).await;
            crate::phase::EDGE_POST_JPEG.since(started);
            if let Some((value, image, dims)) = verified {
                // Must precede defer's durable PUT and SHIP_EARLY: a nonce
                // obtained afterwards could hide a GC which removed the body.
                let gc_nonce = crate::replica::edge::edge_blob_gc_nonce().await;
                match self.defer(&parts.headers, &body, &image, &dims).await {
                    Some((store, id, stripped, eb_mark)) => {
                        parts.headers.insert(crate::edge_body::BODY_HEADER, eb_mark);
                        if let Some(nonce) = gc_nonce.and_then(|value| HeaderValue::from_str(&value).ok()) {
                            parts.headers.insert(crate::edge_body::GC_HEADER, nonce);
                        }
                        if *SIGN
                            && let Some(value) = self.sign_mark(&parts.headers, &id).await
                        {
                            parts.headers.insert(SIGN_HEADER, value);
                        }
                        if *SHIP_EARLY {
                            store.ship(id.clone());
                        }
                        let full = std::mem::replace(&mut body, stripped);
                        deferred = Some((store, id, full, value));
                    }
                    None => {
                        parts.headers.insert(EDGE_HEADER, value);
                    }
                }
                uploaded = Some(image);
            }
        }
        // E579：asia1 への転送を先着順に絞る（応答の見出しが届くまで枠を持つ）。EB は本体を送らないので絞らない
        let forward = match FORWARD_LIMIT.as_ref() {
            Some(permits) if uploaded.is_some() && deferred.is_none() => {
                let waited = std::time::Instant::now();
                let permit = permits.acquire().await.ok();
                crate::phase::EDGE_POST_FORWARD_WAIT.since(waited);
                permit
            }
            _ => None,
        };
        let mut result = self.http.request(rebuild(&parts, body)).await;
        drop(forward);
        if let Some((store, id, full, value)) = deferred {
            match &result {
                // A 5xx can replace 201 after the owner's transaction committed
                // (journal failure / ACK timeout). Keep and ship that body too.
                Ok(response)
                    if response.status() == StatusCode::CREATED
                        || response.status().is_server_error() =>
                {
                    if !*SHIP_EARLY {
                        store.ship(id);
                    }
                }
                Ok(response) if response.status() == StatusCode::MISDIRECTED_REQUEST => {
                    store.discard(&id).await;
                    parts.headers.remove(crate::edge_body::BODY_HEADER);
                    parts.headers.remove(crate::edge_body::GC_HEADER);
                    parts.headers.remove(SIGN_HEADER);
                    parts.headers.insert(EDGE_HEADER, value);
                    result = self.http.request(rebuild(&parts, full)).await;
                }
                Ok(_) => store.discard(&id).await,
                // 投稿が作られたか分からないので後送する（作られていなければ、参照の無い本体は初期化の GC で消える）
                Err(_) if *SHIP_EARLY => {}
                Err(_) => store.ship(id),
            }
        }
        match result {
            Ok(response) => {
                let request_headers = parts.headers;
                let (mut parts, body) = response.into_parts();
                crate::replica::strip_hop_headers(&mut parts.headers);
                crate::replica::edge::remember_edge_write(&request_headers, &parts);
                if local_ack && parts.status.is_success() {
                    let waited = std::time::Instant::now();
                    if !crate::replica::edge::wait_edge_applied(&parts.headers).await {
                        crate::phase::EDGE_POST_LOCAL_ACK_TIMEOUT.record(std::time::Duration::ZERO);
                    }
                    crate::phase::EDGE_POST_LOCAL_ACK.since(waited);
                }
                // E506（E500 の欧米の複製：走行中の画像の GET の中継 1,172・1,023 件）：受け口で検証した画像は asia1 が
                // そのまま本体として保存するので、作成の 201 の応答から画像 ID を読み、本体を写しへ入れる
                if let Some(image) = uploaded.filter(|_| parts.status == StatusCode::CREATED) {
                    let Ok(json) = to_bytes(Body::new(body), RESPONSE_LIMIT).await else {
                        return StatusCode::BAD_GATEWAY.into_response();
                    };
                    if let Some(image_id) = created_image_id(&json) {
                        crate::replica::edge::remember_uploaded_image(image_id, image);
                    }
                    return Response::from_parts(parts, Body::from(json));
                }
                Response::from_parts(parts, Body::new(body))
            }
            Err(err) => {
                eprintln!("edge post: upstream failed: {err}");
                StatusCode::BAD_GATEWAY.into_response()
            }
        }
    }

    /// E869：この利用者の、画像 ID と今の exp の署名。利用者を引けない・署名の計算が失敗したら None（asia1 が従来どおり計算する）
    async fn sign_mark(&self, headers: &HeaderMap, image_id: &str) -> Option<HeaderValue> {
        let started = std::time::Instant::now();
        let (user_id, key) = crate::replica::edge::edge_signing_key(headers)?;
        let exp = crate::image_signature::image_exp_at(chrono::Utc::now().timestamp());
        let id = image_id.to_owned();
        let signature = tokio::task::spawn_blocking(move || {
            crate::image_signature::compute_image_signature(&key, &id, exp)
        })
        .await
        .ok()?;
        crate::phase::EDGE_POST_SIGN.since(started);
        sign_value(&self.token, &user_id, image_id, exp, &signature)
    }

    /// EB：本体を手元に同期して書き、本体を抜いた multipart と印を返す。無効・書けない・抜けないなら None（従来の経路）
    async fn defer(
        &self,
        headers: &HeaderMap,
        body: &Bytes,
        image: &Bytes,
        dims: &Image,
    ) -> Option<(std::sync::Arc<crate::edge_body::Store>, String, Bytes, HeaderValue)> {
        let store = crate::edge_body::STORE.clone()?;
        let stripped = crate::edge_body::strip_image(headers, body.clone()).await?;
        let id = crate::row_id::new_row_id();
        let value = crate::edge_body::mark(&self.token, image.len(), dims, &id)?;
        let started = std::time::Instant::now();
        if let Err(err) = store.put(&id, image.clone()).await {
            eprintln!("edge body: store {id} failed: {err}");
            store.discard(&id).await;
            return None;
        }
        crate::phase::EDGE_BODY_STORE.since(started);
        Some((store, id, stripped, value))
    }

    /// 投稿の最初の "image" ファイル（asia1 の Bind と同じ選び方）を検証し、受理なら印とその画像を返す。それ以外は None
    async fn verify(&self, headers: &HeaderMap, body: Bytes) -> Option<(HeaderValue, Bytes, Image)> {
        let image = first_image(headers, body).await?;
        let _permit = self.permits.acquire().await.ok()?;
        let len = image.len();
        let checked = image.clone();
        let dims =
            tokio::task::spawn_blocking(move || crate::jpeg::validate_blocking(&checked).ok())
                .await
                .ok()??;
        if dims.width > MAX_DIM || dims.height > MAX_DIM {
            return None;
        }
        Some((mark(&self.token, len, &dims)?, image, dims))
    }
}

/// 同じ要求を別の本体で作り直す（421 の送り直しのため、見出しを写す）
fn rebuild(parts: &axum::http::request::Parts, body: Bytes) -> Request {
    let mut request = Request::new(Body::from(body));
    *request.method_mut() = parts.method.clone();
    *request.uri_mut() = parts.uri.clone();
    *request.version_mut() = parts.version;
    *request.headers_mut() = parts.headers.clone();
    request
}

/// 作成の応答（`CreatePostResponse` の imageUrl＝`/api/images/{id}?exp=..&sig=..`）の画像 ID。読めなければ None
fn created_image_id(json: &[u8]) -> Option<&str> {
    #[derive(serde::Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Created<'a> {
        #[serde(borrow)]
        image_url: std::borrow::Cow<'a, str>,
    }
    let created: Created = serde_json::from_slice(json).ok()?;
    let path = match created.image_url {
        std::borrow::Cow::Borrowed(url) => url,
        // エスケープを含む URL は使わない（画像の URL は ASCII だけ）
        std::borrow::Cow::Owned(_) => return None,
    };
    let id = path.strip_prefix("/api/images/")?.split('?').next()?;
    crate::image_pack::canonical_uuid(id).map(|_| id)
}

/// bind.rs の multipart_form と同じく、名前が空でなくファイル名のある最初の "image" を返す
async fn first_image(headers: &HeaderMap, body: Bytes) -> Option<Bytes> {
    let content_type = headers.get(header::CONTENT_TYPE)?.to_str().ok()?;
    if !content_type.starts_with("multipart/form-data") {
        return None;
    }
    let boundary = multer::parse_boundary(content_type).ok()?;
    let stream = futures_util::stream::once(async move { Ok::<_, Infallible>(body) });
    let mut multipart = multer::Multipart::new(stream, boundary);
    while let Some(field) = multipart.next_field().await.ok()? {
        let named_image = field.name() == Some("image");
        let has_file = field.file_name().is_some_and(|name| !name.is_empty());
        let data = field.bytes().await.ok()?;
        if named_image && has_file {
            return Some(data);
        }
    }
    None
}

#[cfg(test)]
mod eb_tests;

#[cfg(test)]
mod tests;
