//! Optional LAN reads of immutable initial image bodies. Public authorization
//! stays in the caller; unavailable or malformed replies fall back to local pack.
use std::sync::LazyLock;
use std::time::Duration;

use axum::body::{Body, to_bytes};
use axum::http::{HeaderValue, Method, Request, StatusCode, Uri};
use bytes::Bytes;
use hyper_util::client::legacy::{Client as HttpClient, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;

pub(super) const MAX_ITEMS: usize = 512;
pub(super) const MAX_BYTES: usize = 32 * 1024 * 1024;

pub(super) struct Client {
    origin: String,
    key: HeaderValue,
    http: HttpClient<HttpConnector, Body>,
    permits: tokio::sync::Semaphore,
    percent: u128,
    // export の一括読み専用の割合と時間切れ（単独 GET と別に決める）
    many_percent: u128,
    many_timeout: Duration,
    timeout: Duration,
    // E1027（P2D）：手元の読みが溜まったときだけ遠隔へ回す設定と、遠隔で待ち・実行中のバイト数
    spill: Option<Spill>,
    inflight: std::sync::atomic::AtomicUsize,
}

/// E1027（P2D）：asia1 のディスク（EBS 125MB/秒）が詰まっている間、初期画像の読みを asia2 のディスクへ回す。
/// 観測（E1026）：asia1 の読みは 2 日目から最後まで 121〜141MB/秒で頭打ち・r_await 3〜5ms。asia2 のディスクは走行中の読み
/// 0〜13MB/秒。W6 の 50%（E927・E928、export の同時 6）で asia の巡回は 3・4 日目に +35〜40%（1 日 +約 7 千点）、
/// 5 日目以降は増えない（asia1 の CPU とルーターが先に上限）。export の同時 3（E972）は手元のディスクの取り合いで決めた値。
/// → 手元の枠（3）はそのままにして、手元の枠が埋まっているときだけ「遠隔の枠」で export を受け、その export の画像は
///   asia2 から読む。単独の画像 GET は、手元の読みの待ちが閾値以上で遠隔の待ちが手元より多くないときだけ回す。
/// - `ISUREAL_IMAGE_PACK_SPILL_EXPORTS`：asia2 から読む export の同時の数。未設定・0 で無効
/// - `ISUREAL_IMAGE_PACK_SPILL_SINGLE_KB`：単独の GET を回す閾値（手元の待ち・実行中の本体、KiB）。未設定・0 で無効
/// - `ISUREAL_IMAGE_PACK_SPILL_DAYS`：asia の日ごとの有効（1）・無効（0）。例 `1,1,1,1,0,0`。並びより後の日は最後の値。
///   未設定は毎日有効
///
/// 撤回は SPILL_* の行を外して deploy unit（割合 PERCENT の動作は従来のまま）
pub(super) struct Spill {
    exports: Option<std::sync::Arc<tokio::sync::Semaphore>>,
    single_bytes: usize,
    days: Vec<bool>,
}

impl Spill {
    fn from_values(
        exports: Option<&str>,
        single_kb: Option<&str>,
        days: Option<&str>,
    ) -> Option<Self> {
        let number =
            |value: Option<&str>| value.and_then(|value| value.trim().parse::<usize>().ok());
        let exports = number(exports).filter(|permits| *permits > 0);
        let single_bytes = number(single_kb).and_then(|kb| kb.checked_mul(1024)).unwrap_or(0);
        (exports.is_some() || single_bytes > 0).then(|| Self {
            exports: exports
                .map(|permits| std::sync::Arc::new(tokio::sync::Semaphore::new(permits))),
            single_bytes,
            days: days
                .map(|value| value.split(',').map(|day| day.trim() == "1").collect())
                .unwrap_or_default(),
        })
    }

    fn from_env() -> Option<Self> {
        let read = |name: &str| std::env::var(name).ok();
        Self::from_values(
            read("ISUREAL_IMAGE_PACK_SPILL_EXPORTS").as_deref(),
            read("ISUREAL_IMAGE_PACK_SPILL_SINGLE_KB").as_deref(),
            read("ISUREAL_IMAGE_PACK_SPILL_DAYS").as_deref(),
        )
    }

    /// asia の day 日目に有効か（0＝最初の期間が開く前は 1 日目と同じ）
    fn day_enabled(&self, day: usize) -> bool {
        self.days
            .get(day.saturating_sub(1))
            .or(self.days.last())
            .copied()
            .unwrap_or(true)
    }

    /// 単独の GET：手元の待ちが閾値以上で、遠隔の待ちが手元より多くないときだけ回す
    fn wants_single(&self, day: usize, local_inflight: usize, remote_inflight: usize) -> bool {
        self.single_bytes > 0
            && self.day_enabled(day)
            && local_inflight >= self.single_bytes
            && remote_inflight <= local_inflight
    }

    /// その日に使える「遠隔の export の枠」
    fn export_permits(&self, day: usize) -> Option<&std::sync::Arc<tokio::sync::Semaphore>> {
        self.exports.as_ref().filter(|_| self.day_enabled(day))
    }
}

/// 遠隔へ出している間、そのバイト数を数える
struct RemoteInflight<'a>(&'a std::sync::atomic::AtomicUsize, usize);

impl<'a> RemoteInflight<'a> {
    fn new(counter: &'a std::sync::atomic::AtomicUsize, bytes: usize) -> Self {
        counter.fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
        Self(counter, bytes)
    }
}

impl Drop for RemoteInflight<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(self.1, std::sync::atomic::Ordering::Relaxed);
    }
}

impl Client {
    fn new(
        origin: &str,
        key: &str,
        percent: u128,
        timeout: Duration,
        limit: usize,
    ) -> Option<Self> {
        let uri: Uri = origin.parse().ok()?;
        if uri.scheme_str() != Some("http")
            || uri
                .authority()
                .is_none_or(|authority| authority.as_str().contains('@'))
            || uri
                .path_and_query()
                .is_some_and(|path| path.as_str() != "/")
            || percent > 100
            || limit == 0
            || timeout.is_zero()
            || !(32..=256).contains(&key.len())
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        {
            return None;
        }
        Some(Self {
            origin: origin.trim_end_matches('/').to_owned(),
            key: key.parse().ok()?,
            http: HttpClient::builder(TokioExecutor::new())
                .pool_max_idle_per_host(limit)
                .build_http(),
            permits: tokio::sync::Semaphore::new(limit),
            percent,
            many_percent: percent,
            many_timeout: timeout,
            timeout,
            spill: None,
            inflight: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// 単独の画像 GET を遠隔で読むか（割合の選択、または手元が詰まっているとき）
    pub(super) fn takes_single(&self, id: u128, local_inflight: usize) -> bool {
        self.selected(id)
            || self.spill.as_ref().is_some_and(|spill| {
                spill.wants_single(
                    crate::admission::asia_day(),
                    local_inflight,
                    self.inflight.load(std::sync::atomic::Ordering::Relaxed),
                )
            })
    }

    /// 今日使える「遠隔の export の枠」（設定が無い・その日は無効なら None）
    pub(super) fn export_spill_permits(&self) -> Option<std::sync::Arc<tokio::sync::Semaphore>> {
        self.spill
            .as_ref()?
            .export_permits(crate::admission::asia_day())
            .cloned()
    }

    pub(super) fn selected(&self, id: u128) -> bool {
        // UUIDs are already distributed. Use the random low half rather than
        // the timestamp prefix of v7 IDs; fixed selection also shares cache.
        (id & u64::MAX as u128) % 100 < self.percent
    }

    pub(super) fn selected_many(&self, id: u128) -> bool {
        (id & u64::MAX as u128) % 100 < self.many_percent
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Bytes,
        cap: usize,
        timeout: Duration,
    ) -> Option<Bytes> {
        let request = Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.origin))
            .header("x-isureal-blob-key", self.key.clone())
            .header("content-type", "application/json")
            .body(Body::from(body))
            .ok()?;
        tokio::time::timeout(timeout, async {
            let _permit = self.permits.acquire().await.ok()?;
            let response = self.http.request(request).await.ok()?;
            if response.status() != StatusCode::OK {
                return None;
            }
            to_bytes(Body::new(response.into_body()), cap).await.ok()
        })
        .await
        .ok()?
    }

    pub(super) async fn read(&self, id: &str, expected: u32) -> Option<Bytes> {
        super::canonical_uuid(id)?;
        if expected as usize > MAX_BYTES {
            return None;
        }
        let _inflight = RemoteInflight::new(&self.inflight, expected as usize);
        let body = self
            .request(
                Method::GET,
                &format!("/_internal/image-pack/{id}"),
                Bytes::new(),
                expected as usize,
                self.timeout,
            )
            .await?;
        (body.len() == expected as usize).then_some(body)
    }

    pub(super) async fn read_many(&self, entries: &[(&str, u32)]) -> Option<Vec<Option<Bytes>>> {
        if entries.len() > MAX_ITEMS {
            return None;
        }
        let total = entries.iter().try_fold(0usize, |total, (id, len)| {
            super::canonical_uuid(id)?;
            total.checked_add(*len as usize)
        })?;
        if total > MAX_BYTES {
            return None;
        }
        let ids: Vec<_> = entries.iter().map(|entry| entry.0).collect();
        let _inflight = RemoteInflight::new(&self.inflight, total);
        let body = self
            .request(
                Method::POST,
                "/_internal/image-pack/batch",
                Bytes::from(serde_json::to_vec(&ids).ok()?),
                total + 4 * entries.len(),
                self.many_timeout,
            )
            .await?;
        decode_batch(body, entries)
    }
}

fn decode_batch(body: Bytes, entries: &[(&str, u32)]) -> Option<Vec<Option<Bytes>>> {
    let mut at = 0usize;
    let mut out = Vec::with_capacity(entries.len());
    for (_, expected) in entries {
        let len = u32::from_be_bytes(body.get(at..at + 4)?.try_into().ok()?);
        at += 4;
        if len == u32::MAX {
            out.push(None);
            continue;
        }
        if len != *expected {
            return None;
        }
        let end = at.checked_add(len as usize)?;
        body.get(at..end)?;
        out.push(Some(body.slice(at..end)));
        at = end;
    }
    (at == body.len()).then_some(out)
}

static REMOTE: LazyLock<Option<Client>> = LazyLock::new(|| {
    let origin = std::env::var("ISUREAL_IMAGE_PACK_REMOTE")
        .ok()
        .filter(|value| !value.is_empty())?;
    let key = std::env::var("ISUREAL_BLOB_KEY").unwrap_or_default();
    let percent = std::env::var("ISUREAL_IMAGE_PACK_REMOTE_PERCENT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(50);
    let millis = std::env::var("ISUREAL_IMAGE_PACK_REMOTE_TIMEOUT_MS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(250);
    let limit = std::env::var("ISUREAL_IMAGE_PACK_REMOTE_CONCURRENCY")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(32);
    let mut client = Client::new(&origin, &key, percent, Duration::from_millis(millis), limit);
    // export の一括読み：割合（既定は PERCENT と同じ）と時間切れ（既定 1000ms）
    if let Some(client) = client.as_mut() {
        if let Some(value) = std::env::var("ISUREAL_IMAGE_PACK_REMOTE_MANY_PERCENT")
            .ok()
            .and_then(|value| value.parse::<u128>().ok())
            .filter(|value| *value <= 100)
        {
            client.many_percent = value;
        }
        client.many_timeout = Duration::from_millis(
            std::env::var("ISUREAL_IMAGE_PACK_REMOTE_MANY_TIMEOUT_MS")
                .ok()
                .and_then(|value| value.parse().ok())
                .filter(|value| *value > 0)
                .unwrap_or(1000),
        );
        client.spill = Spill::from_env();
        if let Some(spill) = client.spill.as_ref() {
            crate::logger::info(&format!(
                "image pack spill: exports {:?}, single threshold {} bytes, days {:?}",
                spill.exports.as_ref().map(|permits| permits.available_permits()),
                spill.single_bytes,
                spill.days
            ));
        }
    }
    if client.is_none() {
        crate::logger::warn("image pack remote configuration invalid; using local reads");
    }
    client
});

pub(super) fn configured() -> Option<&'static Client> {
    REMOTE.as_ref()
}

#[cfg(test)]
mod tests;
