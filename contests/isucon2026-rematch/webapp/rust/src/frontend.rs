//! X5（implementer-02、luvtechno 3・marie673）：asia1 の nginx を外し、アプリが :80 を直接受けるときに nginx が担っていた
//! 仕事をアプリで行う。すべて環境変数で有効にし、未設定なら何もしない（従来どおり nginx の後ろで動く）。
//!
//! - 静的ファイル：`ISUREAL_STATIC_DIR`（例 /home/isucon/webapp/public）を起動時に全部メモリへ読む（約350KB）。
//!   `/api/`・`/_internal/`・`/_imgcache/` 以外の未知の経路は nginx の `try_files $uri /index.html` と同じく、
//!   ファイルが有ればそれを、無ければ index.html を 200 で返す。
//! - 中継：`ISUREAL_RELAY="GET /api/memories=http://192.168.4.10:80,/_internal/blob=http://127.0.0.1:8098"`。
//!   先頭一致した経路を、本文をそのまま流して別の origin へ送る（nginx の proxy_pass と同じ。Host・鍵のヘッダーは
//!   そのまま、hop-by-hop は外す）。asia の Memories GET を asia2 のプロセスへ（E83）、他ホストからの blob API を
//!   手元の blob サービスへ（A7）渡すために使う。中継した要求は中継先のアプリが記録・認可する（nginx のときと同じ）。
//! - アクセスログ：`ISUREAL_ACCESS_LOG`（例 /home/isucon/webapp/access_ltsv.log）に nginx の `isucon_ltsv` と同じ
//!   キーで1行ずつ書く（tools/bench-watch.sh・run-summary.sh がそのまま集計できる）。書き込みは専用スレッドで
//!   まとめて行い（256KB か 1 秒ごと、nginx の buffer=256k flush=1s と同じ）、要求の処理は待たない。
//!   O_APPEND で開くので tools/reset-stats.sh の truncate の後もそのまま続く。
//!
//! guard が読む失敗のアクションログ（journald）はこのモジュールに関係なく従来どおり action_log が出す。
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, LazyLock, Mutex};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use axum::body::{Body, Bytes, HttpBody as _};
use axum::extract::Request;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;

use crate::logger;

mod edge;

// ---------------------------------------------------------------------------
// 静的ファイル
// ---------------------------------------------------------------------------

struct StaticFile {
    content_type: &'static str,
    data: Bytes,
}

struct StaticSite {
    files: HashMap<String, StaticFile>,
}

/// 読み込む合計の上限。public は約350KB で、誤った directory を指しても際限なく読まない
const STATIC_MAX_TOTAL: u64 = 64 * 1024 * 1024;

/// nginx の mime.types のうち public に有り得るものだけ。それ以外は nginx の default_type と同じ
fn content_type_for(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("html" | "htm") => "text/html",
        Some("js" | "mjs") => "application/javascript",
        Some("css") => "text/css",
        Some("svg") => "image/svg+xml",
        Some("json" | "map") => "application/json",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("ico") => "image/x-icon",
        Some("txt") => "text/plain",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        Some("xml") => "text/xml",
        _ => "application/octet-stream",
    }
}

impl StaticSite {
    fn load(root: &Path) -> std::io::Result<Self> {
        let mut files = HashMap::new();
        let mut total = 0_u64;
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            for entry in std::fs::read_dir(&dir)? {
                let entry = entry?;
                let path = entry.path();
                let kind = entry.file_type()?;
                if kind.is_dir() {
                    stack.push(path);
                    continue;
                }
                if !kind.is_file() {
                    continue;
                }
                let Ok(relative) = path.strip_prefix(root) else {
                    continue;
                };
                let Some(relative) = relative.to_str() else {
                    continue;
                };
                let data = std::fs::read(&path)?;
                total += data.len() as u64;
                if total > STATIC_MAX_TOTAL {
                    return Err(std::io::Error::other("static directory is too large"));
                }
                let key = format!("/{}", relative.replace('\\', "/"));
                files.insert(
                    key.clone(),
                    StaticFile {
                        content_type: content_type_for(&key),
                        data: Bytes::from(data),
                    },
                );
            }
        }
        Ok(Self { files })
    }

    /// nginx の `location / { try_files $uri /index.html; }` と同じ解決。`/` は index.html
    fn lookup(&self, path: &str) -> Option<&StaticFile> {
        let path = if path == "/" { "/index.html" } else { path };
        self.files
            .get(path)
            .or_else(|| self.files.get("/index.html"))
    }
}

static SITE: LazyLock<Option<StaticSite>> = LazyLock::new(|| {
    let root = std::env::var_os("ISUREAL_STATIC_DIR").filter(|value| !value.is_empty())?;
    match StaticSite::load(Path::new(&root)) {
        Ok(site) => {
            logger::info(&format!("static site loaded: {} files", site.files.len()));
            Some(site)
        }
        Err(err) => {
            logger::error("static site unavailable", &err);
            None
        }
    }
});

/// 経路が API・内部・画像キャッシュの名前空間か（静的ファイルの対象外。これらの未知の経路は従来どおり 404）
fn reserved_path(path: &str) -> bool {
    path.starts_with("/api/")
        || path == "/api"
        || path.starts_with("/_internal/")
        || path.starts_with("/_imgcache/")
}

/// 静的ファイルの応答。無効・対象外なら None（呼び出し側が従来の 404 を返す）
pub fn static_response(req: &Request) -> Option<Response> {
    let site = SITE.as_ref()?;
    let path = req.uri().path();
    if reserved_path(path) {
        return None;
    }
    // nginx の静的ファイルは GET・HEAD・POST だけ受け、他は 405
    if !matches!(*req.method(), Method::GET | Method::HEAD | Method::POST) {
        return Some(StatusCode::METHOD_NOT_ALLOWED.into_response());
    }
    let file = site.lookup(path)?;
    Some(
        (
            StatusCode::OK,
            [(
                header::CONTENT_TYPE,
                HeaderValue::from_static(file.content_type),
            )],
            file.data.clone(),
        )
            .into_response(),
    )
}

// ---------------------------------------------------------------------------
// 中継
// ---------------------------------------------------------------------------

struct Route {
    method: Option<Method>,
    prefix: String,
    origin: String,
    /// G1：経路の先頭の `=` で完全一致（`GET =/api/me` は /api/me/export を含まない）
    exact: bool,
    /// G1：asia2 の状態の写しへの経路（`ISUREAL_RELAY_REPLICA`）。中継の署名を付けず、写しが鮮度を確かめて答える
    replica: bool,
}

struct Relay {
    http: Client<HttpConnector, Body>,
    routes: Vec<Route>,
}

/// nginx の proxy_read_timeout（既定 60s）と同じ上限
const RELAY_TIMEOUT: Duration = Duration::from_secs(60);

fn parse_routes(spec: &str) -> Result<Vec<Route>, String> {
    parse_routes_as(spec, false)
}

fn parse_routes_as(spec: &str, replica: bool) -> Result<Vec<Route>, String> {
    let mut routes = Vec::new();
    for entry in spec
        .split(',')
        .map(str::trim)
        .filter(|entry| !entry.is_empty())
    {
        // G1：経路の先頭の `=`（完全一致）とぶつからないよう、送り先との区切りは最後の `=`（送り先の origin には `=` が無い）
        let (target, origin) = entry
            .rsplit_once('=')
            .ok_or_else(|| format!("relay entry without '=': {entry}"))?;
        let (method, prefix) = match target.trim().split_once(' ') {
            Some((method, prefix)) => (
                Some(
                    Method::from_bytes(method.trim().as_bytes())
                        .map_err(|_| format!("invalid relay method: {method}"))?,
                ),
                prefix.trim(),
            ),
            None => (None, target.trim()),
        };
        let (exact, prefix) = match prefix.strip_prefix('=') {
            Some(path) => (true, path),
            None => (false, prefix),
        };
        if !prefix.starts_with('/') {
            return Err(format!("relay prefix must start with '/': {prefix}"));
        }
        let origin = origin.trim().trim_end_matches('/');
        let uri: axum::http::Uri = origin
            .parse()
            .map_err(|_| format!("invalid relay origin: {origin}"))?;
        if uri.scheme_str() != Some("http")
            || uri.authority().is_none_or(|a| a.as_str().contains('@'))
            || uri.path_and_query().is_some_and(|p| p.as_str() != "/")
        {
            return Err(format!(
                "relay origin must be an HTTP origin without path or credentials: {origin}"
            ));
        }
        routes.push(Route {
            method,
            prefix: prefix.to_owned(),
            origin: origin.to_owned(),
            exact,
            replica,
        });
    }
    Ok(routes)
}

impl Relay {
    fn route(&self, method: &Method, path: &str) -> Option<&Route> {
        self.routes.iter().find(|route| {
            route.method.as_ref().is_none_or(|m| m == method)
                && if route.exact {
                    path == route.prefix
                } else {
                    path.starts_with(&route.prefix)
                }
        })
    }

    /// 中継先の応答をそのまま返す。失敗は 502（nginx の proxy と同じ）
    async fn forward(&self, route: &Route, mut request: Request) -> Response {
        let path = request
            .uri()
            .path_and_query()
            .map_or("/", |p| p.as_str())
            .to_owned();
        let Ok(uri) = format!("{}{path}", route.origin).parse() else {
            return unavailable();
        };
        *request.uri_mut() = uri;
        // Host・X-Client-IP・鍵などはそのまま渡す（nginx の proxy_set_header Host $host と同じ）。hop-by-hop は外す
        crate::replica::strip_hop_headers(request.headers_mut());
        let pending = self.http.request(request);
        let response = match tokio::time::timeout(RELAY_TIMEOUT, pending).await {
            Ok(Ok(response)) => response,
            Ok(Err(err)) => {
                logger::error("relay failed", &err);
                return unavailable();
            }
            Err(_) => return unavailable(),
        };
        let (mut parts, body) = response.into_parts();
        crate::replica::strip_hop_headers(&mut parts.headers);
        Response::from_parts(parts, Body::new(body))
    }
}

fn unavailable() -> Response {
    crate::api_error::new_api_error(StatusCode::BAD_GATEWAY, "relay_unavailable").into_response()
}

static RELAY: LazyLock<Option<Relay>> = LazyLock::new(|| {
    let spec = std::env::var("ISUREAL_RELAY").unwrap_or_default();
    // G1（asia1 の前段）：asia の読み取りを asia2 の状態の写しへ（例 `GET =/api/me,GET /api/feeds=http://192.168.4.10:8080`）
    let replica_spec = std::env::var("ISUREAL_RELAY_REPLICA").unwrap_or_default();
    let routes = parse_routes(&spec).and_then(|mut routes| {
        routes.extend(parse_routes_as(&replica_spec, true)?);
        Ok(routes)
    });
    match routes {
        Ok(routes) if !routes.is_empty() => Some(Relay {
            http: Client::builder(TokioExecutor::new())
                .pool_max_idle_per_host(256)
                .pool_idle_timeout(Duration::from_secs(300))
                .build_http(),
            routes,
        }),
        Ok(_) => None,
        Err(err) => panic!("invalid ISUREAL_RELAY: {err}"),
    }
});

/// G1：複製（欧米・asia2）が持ち主へ戻した要求か（複製は Host を `<地域>.isureal.internal` にして送る）
fn forwarded_by_replica(headers: &axum::http::HeaderMap) -> bool {
    headers
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|host| {
            host.split(':')
                .next()
                .is_some_and(|name| name.ends_with(".isureal.internal"))
        })
}

/// 先頭一致した経路を別の origin へ中継する。最も外側の層に置く（中継先が記録・認可する）
/// relay_middleware を残すか：前段の中継（`ISUREAL_RELAY`・`ISUREAL_RELAY_REPLICA`）があるか、
/// 欧米の直受け（`ISUREAL_EDGE_FRONTEND=1`、try/impl-edge-frontend：この層の中で経路・署名の除去・EB を行う）か
pub fn relay_enabled() -> bool {
    RELAY.is_some() || std::env::var("ISUREAL_EDGE_FRONTEND").as_deref() == Ok("1")
}

pub async fn relay_middleware(mut req: Request, next: Next) -> Response {
    if let Some(edge) = edge::for_request(&req) {
        return edge.dispatch(req, next).await;
    }
    let Some(relay) = RELAY.as_ref() else {
        return next.run(req).await;
    };
    let Some(route) = relay.route(req.method(), req.uri().path()) else {
        return next.run(req).await;
    };
    // G1：写しへの経路。複製が持ち主へ戻した要求（Host が *.isureal.internal）は送り直さない（輪を作らない）。
    // 中継の署名は付けない（付けると asia2 は鮮度を確かめずに答える）。利用者が付けた同名のヘッダは外す
    if route.replica {
        if forwarded_by_replica(req.headers()) {
            return next.run(req).await;
        }
        req.headers_mut()
            .remove(crate::session::RELAY_SESSION_HEADER);
        crate::phase::FRONT_RELAY_REPLICA.record(Duration::ZERO);
        return relay.forward(route, req).await;
    }
    // I3：API の中継（Memories）はセッションを asia1 のメモリで検証し、署名して渡す（ログインは asia1 のログにだけある）
    if req.uri().path().starts_with("/api/") {
        let session = match crate::session::prepare_relay(&mut req).await {
            Ok(session) => session,
            Err(err) => return err.into_response(),
        };
        // P2：初期データの pack で答えられる Memories は中継せず、このプロセスの handler で返す
        // （走行中に投稿した作者の走行の日付を含む期間は従来どおり asia2 へ）
        if *req.method() == axum::http::Method::GET
            && let Some(session) = session.as_ref()
            && let Some((start, end)) =
                crate::history_pack::period_of(req.uri().path(), req.uri().query())
            && crate::history_pack::can_answer(&session.user_id, start, end)
        {
            return next.run(req).await;
        }
        // E841：pack で答えられない（走行中に投稿した利用者の当期の）asia の Memories は asia2 へ中継され、asia1 の
        // handler の日ごとの流量の門を通らなかった（最終日 832 件、完了で数えて最大 279 件/秒）。中継の前に同じ門を通す
        if *RELAY_HISTORY_GATE
            && let Some(session) = session.as_ref()
            && session.region == "asia"
            && req.uri().path().starts_with("/api/memories")
        {
            crate::admission::history_gate("asia").await;
        }
    }
    relay.forward(route, req).await
}

/// `ISUREAL_RELAY_HISTORY_GATE=1` で中継する asia の Memories にも日ごとの流量の門を掛ける（既定は従来どおり）
static RELAY_HISTORY_GATE: LazyLock<bool> =
    LazyLock::new(|| std::env::var("ISUREAL_RELAY_HISTORY_GATE").as_deref() == Ok("1"));

// ---------------------------------------------------------------------------
// アクセスログ（LTSV）
// ---------------------------------------------------------------------------

const ACCESS_LOG_FLUSH_BYTES: usize = 256 * 1024;
const ACCESS_LOG_FLUSH_EVERY: Duration = Duration::from_secs(1);
/// 書き込みスレッドが追いつかないときに要求を待たせず捨てる上限（行数）
const ACCESS_LOG_QUEUE: usize = 65536;

enum AccessSink {
    Channel(mpsc::SyncSender<String>),
    /// `ISUREAL_ACCESS_LOG_BATCH=1`：行をスレッドごとのバッファに積み、書き手が `BATCH_EVERY` ごとに回収する
    Batched,
}

const BATCH_EVERY: Duration = Duration::from_millis(100);
/// 1 スレッドのバッファの上限（書き手が止まったときに行を捨てる）
const BATCH_MAX_BYTES: usize = 64 << 20;

type LineBuffer = Arc<Mutex<String>>;

static BATCH_BUFFERS: Mutex<Vec<LineBuffer>> = Mutex::new(Vec::new());

thread_local! {
    static BATCH_LOCAL: LineBuffer = {
        let buffer = LineBuffer::default();
        BATCH_BUFFERS.lock().unwrap().push(buffer.clone());
        buffer
    };
    /// 時刻の文字列は同じ秒の間は使い回す
    static BATCH_TIME: std::cell::RefCell<(i64, String)> = const { std::cell::RefCell::new((i64::MIN, String::new())) };
}

fn cached_access_log_time() -> String {
    let now = chrono::Utc::now();
    let secs = now.timestamp();
    BATCH_TIME.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.0 != secs {
            *cache = (secs, access_log_time(now));
        }
        cache.1.clone()
    })
}

/// 全スレッドのバッファを空にして書き出す（バッファの順＝スレッドごと。行の時刻は秒精度なので順序の入れ替わりは 100ms 以内）
fn drain_batched<W: std::io::Write>(writer: &mut W, taken: &mut String) {
    let buffers: Vec<LineBuffer> = BATCH_BUFFERS.lock().unwrap().clone();
    for buffer in &buffers {
        let mut buffer = buffer.lock().unwrap();
        if !buffer.is_empty() {
            std::mem::swap(&mut *buffer, taken);
            drop(buffer);
            let _ = writer.write_all(taken.as_bytes());
            taken.clear();
        }
    }
    let _ = writer.flush();
}

fn run_batched_writer<W: std::io::Write>(mut writer: W, every: Duration) {
    let mut taken = String::new();
    loop {
        std::thread::sleep(every);
        drain_batched(&mut writer, &mut taken);
    }
}

static ACCESS_LOG: LazyLock<Option<AccessSink>> = LazyLock::new(|| {
    let path = std::env::var_os("ISUREAL_ACCESS_LOG").filter(|value| !value.is_empty())?;
    let file = match std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(err) => {
            logger::error("access log unavailable", &err);
            return None;
        }
    };
    if std::env::var("ISUREAL_ACCESS_LOG_BATCH").as_deref() == Ok("1") {
        std::thread::Builder::new()
            .name("access-log".to_owned())
            .spawn(move || {
                run_batched_writer(
                    std::io::BufWriter::with_capacity(ACCESS_LOG_FLUSH_BYTES * 2, file),
                    BATCH_EVERY,
                )
            })
            .expect("access log thread");
        return Some(AccessSink::Batched);
    }
    let (tx, rx) = mpsc::sync_channel::<String>(ACCESS_LOG_QUEUE);
    std::thread::Builder::new()
        .name("access-log".to_owned())
        .spawn(move || {
            let writer = std::io::BufWriter::with_capacity(ACCESS_LOG_FLUSH_BYTES * 2, file);
            run_access_log_writer(&rx, writer, ACCESS_LOG_FLUSH_EVERY, ACCESS_LOG_FLUSH_BYTES);
        })
        .expect("access log thread");
    Some(AccessSink::Channel(tx))
});

/// 書き込みスレッドの本体。最初の未書き出し行から `flush_every` 以内（か `flush_bytes` 到達）で flush する。
/// 待ち時間は固定でなく期限までの残り（V107：固定 1 秒の待ちと「次の行が来てから判定」の組で、900ms 間隔の
/// 2 件の最初の行が 1 秒を超えて残った）。送り手が全部閉じたら残りを書いて終わる
fn run_access_log_writer<W: std::io::Write>(
    rx: &mpsc::Receiver<String>,
    mut writer: W,
    flush_every: Duration,
    flush_bytes: usize,
) {
    let mut pending = 0_usize;
    let mut first_pending: Option<Instant> = None;
    loop {
        let wait = first_pending.map_or(flush_every, |since| {
            flush_every.saturating_sub(since.elapsed())
        });
        match rx.recv_timeout(wait) {
            Ok(line) => {
                first_pending.get_or_insert_with(Instant::now);
                pending += line.len();
                let _ = writer.write_all(line.as_bytes());
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let _ = writer.flush();
                return;
            }
        }
        let due = first_pending.is_some_and(|since| since.elapsed() >= flush_every);
        if pending >= flush_bytes || due {
            let _ = writer.flush();
            pending = 0;
            first_pending = None;
        }
    }
}

fn header_or_dash(headers: &axum::http::HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .filter(|value| !value.is_empty())
        .map_or_else(|| "-".to_owned(), |value| value.replace(['\t', '\n'], " "))
}

/// nginx の isucon_ltsv と同じキー。uptime・uheader は reqtime と同じ（中継の有無を問わずアプリの処理時間）、
/// uconnect は 0、conn・connreq は持たないので `-`。流す本文（SSE・中継）の size は大きさが分かるときだけ
#[allow(clippy::too_many_arguments)]
fn ltsv_line(
    time: &str,
    status: u16,
    method: &Method,
    uri: &str,
    elapsed: Duration,
    size: Option<u64>,
    country: &str,
    client_ip: &str,
    request_length: &str,
) -> String {
    let mut line = String::with_capacity(256);
    write_ltsv_line(&mut line, time, status, method, uri, elapsed, size, country, client_ip, request_length);
    line
}

#[allow(clippy::too_many_arguments)]
fn write_ltsv_line(
    out: &mut String,
    time: &str,
    status: u16,
    method: &Method,
    uri: &str,
    elapsed: Duration,
    size: Option<u64>,
    country: &str,
    client_ip: &str,
    request_length: &str,
) {
    use std::fmt::Write;
    let secs = elapsed.as_secs_f64();
    let size = size.map_or_else(|| "-".to_owned(), |size| size.to_string());
    let uri = if uri.contains(['\t', '\n']) {
        std::borrow::Cow::Owned(uri.replace(['\t', '\n'], " "))
    } else {
        std::borrow::Cow::Borrowed(uri)
    };
    let _ = writeln!(
        out,
        "time:{time}\tstatus:{status}\tmethod:{method}\turi:{uri}\treqtime:{secs:.3}\tuptime:{secs:.3}\tsize:{size}\tcc:{country}\tuconnect:0.000\tuheader:{secs:.3}\tconn:-\tconnreq:-\tcid:{client_ip}\treqlen:{request_length}",
    );
}

fn access_log_time(time: chrono::DateTime<chrono::Utc>) -> String {
    // nginx の $time_iso8601 と同じ秒精度・UTC オフセット。strftime の解析を省く。
    time.to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

/// LTSV のアクセスログ（`ISUREAL_ACCESS_LOG`）を書くか。無ければ access_log_middleware は素通り
pub fn access_log_enabled() -> bool {
    ACCESS_LOG.is_some()
}

pub async fn access_log_middleware(req: Request, next: Next) -> Response {
    let Some(sink) = ACCESS_LOG.as_ref() else {
        return next.run(req).await;
    };
    let started = Instant::now();
    let time = match sink {
        AccessSink::Batched => cached_access_log_time(),
        AccessSink::Channel(_) => access_log_time(chrono::Utc::now()),
    };
    let method = req.method().clone();
    let uri = req
        .uri()
        .path_and_query()
        .map_or("/", |p| p.as_str())
        .to_owned();
    let country = header_or_dash(req.headers(), "x-country-code");
    let client_ip = header_or_dash(req.headers(), "x-client-ip");
    let request_length = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .map_or_else(|| "0".to_owned(), str::to_owned);
    let response = next.run(req).await;
    // export's streamed ZIP has no exact body hint, but supplies its full length.
    // This is the known response length, not bytes confirmed sent before a disconnect.
    let size = if method == Method::HEAD {
        // HEAD may advertise the GET length but sends no response body.
        Some(0)
    } else {
        response.body().size_hint().exact().or_else(|| {
            response
                .headers()
                .get(header::CONTENT_LENGTH)?
                .to_str()
                .ok()?
                .parse::<u64>()
                .ok()
        })
    };
    match sink {
        AccessSink::Channel(tx) => {
            let line = ltsv_line(
                &time,
                response.status().as_u16(),
                &method,
                &uri,
                started.elapsed(),
                size,
                &country,
                &client_ip,
                &request_length,
            );
            // 書き込みが詰まっていても要求を待たせない（行は捨てる）
            let _ = tx.try_send(line);
        }
        AccessSink::Batched => BATCH_LOCAL.with(|buffer| {
            let mut buffer = buffer.lock().unwrap();
            if buffer.len() < BATCH_MAX_BYTES {
                write_ltsv_line(
                    &mut buffer,
                    &time,
                    response.status().as_u16(),
                    &method,
                    &uri,
                    started.elapsed(),
                    size,
                    &country,
                    &client_ip,
                    &request_length,
                );
            }
        }),
    }
    response
}

#[cfg(test)]
#[path = "frontend/access_log_time_tests.rs"]
mod access_log_time_tests;

#[cfg(test)]
#[path = "frontend/access_log_size_tests.rs"]
mod access_log_size_tests;

#[cfg(test)]
#[path = "frontend/edge_tests.rs"]
mod edge_tests;

#[cfg(test)]
mod tests;
