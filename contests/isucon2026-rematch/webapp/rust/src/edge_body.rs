//! EB（investigator、#53060 の欧米の投稿：europe1 の /api/posts は reqtime 2.07 秒のうち upstream 1.28 秒が約 500KB の本体を
//! asia1 へ送る時間。E537 の最終日は 3.5〜3.9 秒）：欧米の受け口が検証した本体を手元のディスクへ同期して書き、asia1 へは
//! 本体を抜いた投稿（メタデータ）だけを送る。201 の後に本体を asia2 の blob サービスへ後送する。
//!
//! - 受け口（europe1・america1）：`ISUREAL_EDGE_BODY_DIR` があれば有効。本体は fsync してから asia1 へ送る（耐久性は下げない）。
//!   後送は `ISUREAL_EDGE_BODY_SHIP_URL`（asia2 の blob の origin）へ、同時 `ISUREAL_EDGE_BODY_SHIP_CONCURRENCY`（既定 4）。
//!   後送が済んだら手元の本体を消す。再起動時は手元に残った本体を全て後送し直す。
//!   `ISUREAL_EDGE_BODY_LISTEN`（例 192.168.1.20:8097）で、後送前の本体を blob と同じ形（GET /_internal/blobs/{id}、鍵）で返す。
//! - asia1：`ISUREAL_EDGE_BODY_TRUST=1` のときだけ印（token・長さ・寸法・画像 ID）を信じ、本体の PUT を省いて
//!   `blob_external=true` の参照を入れる。信じない設定で印付きの投稿が来たら 421 を返し、受け口は本体付きで送り直す。
//!   本体の読み出しは asia2 が 404 なら `ISUREAL_EDGE_BODY_ORIGINS`（受け口の一覧）から取る。
//! - 撤回：受け口の `ISUREAL_EDGE_BODY_DIR` を外して deploy（手元に残った本体は外す前に後送が済むのを待つ）。
//!   入れる順は asia1（TRUST・ORIGINS）→ 受け口、外す順は受け口 → asia1。
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::extract::Path as UrlPath;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures_util::StreamExt;
use subtle::ConstantTimeEq;

use crate::image_blob::RemoteBlob;
use crate::jpeg::Image;

pub(crate) const BODY_HEADER: &str = "x-isureal-edge-body";
pub(crate) const GC_HEADER: &str = "x-isureal-edge-gc";
pub(crate) static GC_PROOF: LazyLock<bool> =
    LazyLock::new(|| std::env::var("ISUREAL_EDGE_BODY_GC_PROOF").as_deref() == Ok("1"));

static TRUST: LazyLock<bool> = LazyLock::new(|| std::env::var("ISUREAL_EDGE_BODY_TRUST").as_deref() == Ok("1"));

static ORIGINS: LazyLock<Vec<RemoteBlob>> = LazyLock::new(|| {
    std::env::var("ISUREAL_EDGE_BODY_ORIGINS")
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|origin| !origin.is_empty())
        .filter_map(|origin| match RemoteBlob::new(origin, false) {
            Ok(remote) => Some(remote),
            Err(err) => {
                eprintln!("edge body: origin {origin}: {err}");
                None
            }
        })
        .collect()
});

pub(crate) struct Trusted {
    pub image_id: String,
    pub image: Image,
    pub gc_nonce: Option<String>,
}

/// asia1：受け口の印。None なら印が無い。Some(None) は印が有るが信じない（421 で本体付きの送り直しを頼む）
pub(crate) fn trusted(headers: &HeaderMap, token: Option<&str>, image_len: usize) -> Option<Option<Trusted>> {
    let value = headers.get(BODY_HEADER)?;
    // 本体の付いた投稿では印を見ない（受け口は本体を抜いたときだけ印を付ける）
    if image_len != 0 {
        return None;
    }
    if !*TRUST {
        return Some(None);
    }
    Some(token.and_then(|token| {
        let mut trusted = parse_mark(value.to_str().ok()?, token)?;
        // Only a valid durable-body mark may attach a GC proof. An ordinary
        // client header can never turn a missing body into an accepted write.
        trusted.gc_nonce = headers.get(GC_HEADER).and_then(|value| value.to_str().ok())
            .filter(|nonce| crate::image_pack::canonical_uuid(nonce).is_some())
            .map(str::to_owned);
        Some(trusted)
    }))
}

fn parse_mark(value: &str, token: &str) -> Option<Trusted> {
    let mut parts = value.split(';');
    let given = parts.next()?;
    if !bool::from(given.as_bytes().ct_eq(token.as_bytes())) {
        return None;
    }
    let len: usize = parts.next()?.parse().ok()?;
    let width: u16 = parts.next()?.parse().ok()?;
    let height: u16 = parts.next()?.parse().ok()?;
    let image_id = parts.next()?;
    if parts.next().is_some() || len == 0 || crate::image_pack::canonical_uuid(image_id).is_none() {
        return None;
    }
    Some(Trusted {
        image_id: image_id.to_owned(),
        image: Image { width, height },
        gc_nonce: None,
    })
}

pub(crate) fn mark(token: &str, len: usize, image: &Image, image_id: &str) -> Option<HeaderValue> {
    HeaderValue::from_str(&format!("{token};{len};{};{};{image_id}", image.width, image.height)).ok()
}

/// asia1：asia2 に無い本体を受け口から取る（後送の前）。どれにも無ければ None
pub(crate) async fn fetch(id: &str) -> Option<Vec<u8>> {
    for origin in ORIGINS.iter() {
        if let Ok(data) = origin.get(id).await {
            crate::phase::EDGE_BODY_FALLBACK.record(Duration::ZERO);
            return Some(data);
        }
    }
    None
}

/// HEAD only: a missing/failed origin must not hide a durable copy on another edge.
pub(crate) async fn exists(id: &str) -> bool {
    let mut checks: futures_util::stream::FuturesUnordered<_> =
        ORIGINS.iter().map(|origin| origin.exists(id)).collect();
    while let Some(result) = checks.next().await {
        if result.unwrap_or(false) {
            return true;
        }
    }
    false
}

/// 受け口の手元ストア（`ISUREAL_EDGE_BODY_DIR` があるときだけ）
pub(crate) struct Store {
    directory: PathBuf,
    ship: RemoteBlob,
    permits: tokio::sync::Semaphore,
}

pub(crate) static STORE: LazyLock<Option<Arc<Store>>> = LazyLock::new(|| {
    let directory = PathBuf::from(std::env::var_os("ISUREAL_EDGE_BODY_DIR").filter(|v| !v.is_empty())?);
    let origin = std::env::var("ISUREAL_EDGE_BODY_SHIP_URL").ok().filter(|v| !v.is_empty());
    let ship = match origin.map(|origin| RemoteBlob::new(&origin, true)) {
        Some(Ok(ship)) => ship,
        Some(Err(err)) => {
            eprintln!("edge body: ship origin: {err}; disabled");
            return None;
        }
        None => {
            eprintln!("edge body: ISUREAL_EDGE_BODY_SHIP_URL is not set; disabled");
            return None;
        }
    };
    Some(Arc::new(Store {
        directory,
        ship,
        permits: tokio::sync::Semaphore::new(std::env::var("ISUREAL_EDGE_BODY_SHIP_CONCURRENCY")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(4)),
    }))
});

impl Store {
    /// 本体を同期して書く（書けたら Ok。asia1 へ送る前に呼ぶ）
    pub(crate) async fn put(&self, id: &str, data: Bytes) -> anyhow::Result<()> {
        let directory = self.directory.clone();
        let id = id.to_owned();
        tokio::task::spawn_blocking(move || crate::image_blob::store_durable(&directory, &id, &data)).await?
    }

    /// asia1 が投稿を作らなかったときに消す
    pub(crate) async fn discard(&self, id: &str) {
        let _ = tokio::fs::remove_file(self.directory.join(id)).await;
    }

    /// 201 の後：asia2 へ後送し、済んだら手元を消す。失敗は間を空けて繰り返す
    pub(crate) fn ship(self: &Arc<Self>, id: String) {
        let store = self.clone();
        tokio::spawn(async move {
            let path = store.directory.join(&id);
            let mut delay = Duration::from_millis(200);
            loop {
                let shipped = async {
                    let _permit = store.permits.acquire().await?;
                    let data = match tokio::fs::read(&path).await {
                        Ok(data) => data,
                        // 既に後送済み（再走査と重なった）
                        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
                        Err(err) => return Err(err.into()),
                    };
                    let started = std::time::Instant::now();
                    store.ship.put(&id, Bytes::from(data)).await?;
                    crate::phase::EDGE_BODY_SHIP.since(started);
                    tokio::fs::remove_file(&path).await.or_else(|err| match err.kind() {
                        std::io::ErrorKind::NotFound => Ok(()),
                        _ => Err(err),
                    })?;
                    Ok::<_, anyhow::Error>(())
                }
                .await;
                match shipped {
                    Ok(()) => return,
                    Err(err) => {
                        eprintln!("edge body: ship {id} failed: {err}");
                        tokio::time::sleep(delay).await;
                        delay = (delay * 2).min(Duration::from_secs(5));
                    }
                }
            }
        });
    }

    /// 起動時：書きかけを消し、残った本体を全て後送し直す
    fn resume(self: &Arc<Self>) {
        for id in pending(&self.directory) {
            self.ship(id);
        }
    }

    async fn serve(&self, id: &str, headers: &HeaderMap) -> Response {
        let authorized = crate::image_blob::authorized_key(headers);
        if !authorized || crate::image_pack::canonical_uuid(id).is_none() {
            return StatusCode::NOT_FOUND.into_response();
        }
        match tokio::fs::read(self.directory.join(id)).await {
            Ok(data) => crate::response::blob(StatusCode::OK, "image/jpeg", data)
                .unwrap_or_else(|_| StatusCode::INTERNAL_SERVER_ERROR.into_response()),
            Err(_) => StatusCode::NOT_FOUND.into_response(),
        }
    }

    async fn head(&self, id: &str, headers: &HeaderMap) -> StatusCode {
        if !crate::image_blob::authorized_key(headers)
            || crate::image_pack::canonical_uuid(id).is_none()
        {
            return StatusCode::NOT_FOUND;
        }
        match tokio::fs::metadata(self.directory.join(id)).await {
            Ok(metadata) if metadata.is_file() => StatusCode::OK,
            Ok(_) => StatusCode::NOT_FOUND,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => StatusCode::NOT_FOUND,
            Err(_) => StatusCode::SERVICE_UNAVAILABLE,
        }
    }
}

fn pending(directory: &Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut ids = Vec::new();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if name.starts_with(".upload-") && name.ends_with(".tmp") {
            let _ = std::fs::remove_file(entry.path());
        } else if crate::image_pack::canonical_uuid(&name).is_some() {
            ids.push(name);
        }
    }
    ids
}

/// 受け口のプロセスで1回：残りの後送を始め、`ISUREAL_EDGE_BODY_LISTEN` があれば後送前の本体を返す
pub(crate) fn start() {
    let Some(store) = STORE.clone() else {
        return;
    };
    store.resume();
    let Some(addr) = std::env::var("ISUREAL_EDGE_BODY_LISTEN")
        .ok()
        .and_then(|value| value.parse::<std::net::SocketAddr>().ok())
    else {
        return;
    };
    tokio::spawn(async move {
        let listener = match tokio::net::TcpListener::bind(addr).await {
            Ok(listener) => listener,
            Err(err) => {
                eprintln!("edge body: bind {addr} failed: {err}");
                return;
            }
        };
        let head_store = store.clone();
        let app = axum::Router::new().route(
            "/_internal/blobs/{id}",
            axum::routing::get(move |UrlPath(id): UrlPath<String>, headers: HeaderMap| {
                let store = store.clone();
                async move { store.serve(&id, &headers).await }
            }).head(move |UrlPath(id): UrlPath<String>, headers: HeaderMap| {
                let store = head_store.clone();
                async move { store.head(&id, &headers).await }
            }),
        );
        if let Err(err) = axum::serve(listener, app).await {
            eprintln!("edge body: serve failed: {err}");
        }
    });
}

/// 本体を抜いた multipart（最初の "image" ファイルの中身だけを空にする。他の部分はそのまま）。
/// 名前・ファイル名・Content-Type に引用符や改行があれば None（従来どおり本体付きで送る）
pub(crate) async fn strip_image(headers: &HeaderMap, body: Bytes) -> Option<Bytes> {
    let content_type = headers.get(axum::http::header::CONTENT_TYPE)?.to_str().ok()?;
    let boundary = multer::parse_boundary(content_type).ok()?;
    let stream = futures_util::stream::once(async move { Ok::<_, std::convert::Infallible>(body) });
    let mut multipart = multer::Multipart::new(stream, boundary.clone());
    let safe = |text: &str| !text.contains(['"', '\r', '\n', '\\']);
    let mut out = Vec::new();
    let mut stripped = false;
    while let Some(field) = multipart.next_field().await.ok()? {
        let name = field.name().map(str::to_owned);
        let filename = field.file_name().map(str::to_owned);
        let field_type = field.content_type().map(ToString::to_string);
        let data = field.bytes().await.ok()?;
        let Some(name) = name else {
            // 名前の無い部分は asia1 の Bind も読まないので落とす
            continue;
        };
        if !safe(&name) || filename.as_deref().is_some_and(|f| !safe(f)) || field_type.as_deref().is_some_and(|t| !safe(t)) {
            return None;
        }
        out.extend_from_slice(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"").as_bytes());
        if let Some(filename) = &filename {
            out.extend_from_slice(format!("; filename=\"{filename}\"").as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        if let Some(field_type) = &field_type {
            out.extend_from_slice(format!("Content-Type: {field_type}\r\n").as_bytes());
        }
        out.extend_from_slice(b"\r\n");
        let is_image = !stripped && name == "image" && filename.as_deref().is_some_and(|f| !f.is_empty());
        if is_image {
            stripped = true;
        } else {
            out.extend_from_slice(&data);
        }
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(format!("--{boundary}--\r\n").as_bytes());
    stripped.then(|| Bytes::from(out))
}

#[cfg(test)]
mod tests;
