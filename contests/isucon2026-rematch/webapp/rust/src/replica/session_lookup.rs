//! 15b：持ち主が未知の token を受けたときの、欧米の複製へのセッションの問い合わせ（問い合わせる側と答える待受）と、
//! 取り消したセッションの記録
use super::*;

/// 15b の修正（main、E433 の FAIL）：欧米の複製が手元で発行したセッションは、持ち主へ列で後から届くので、届く前に
/// 持ち主（asia1）へ来た要求は 401 になった（session_import 平均 221〜233ms）。持ち主は未知の token を受けたら、
/// `ISUREAL_SESSION_LOOKUP`（例 http://192.168.2.10:8097,http://192.168.3.10:8097）の複製へ並行に問い合わせ、
/// 複製が知っているセッションなら持ち主の追記ログに取り込んでから通す（取り込みは従来の login_with_log と同じ）。
/// 複製側は `ISUREAL_SESSION_LOOKUP_LISTEN` の専用の待受で答える（複製の dispatch は /_internal/ を 404 にするため）。
static SESSION_LOOKUP: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(|| {
    std::env::var("ISUREAL_SESSION_LOOKUP")
        .unwrap_or_default()
        .split(',')
        .map(|origin| origin.trim().trim_end_matches('/').to_owned())
        .filter(|origin| !origin.is_empty())
        .collect()
});

static LOOKUP_TOKEN: std::sync::LazyLock<Option<HeaderValue>> =
    std::sync::LazyLock::new(|| token_from_env().ok());

static LOOKUP_HTTP: std::sync::LazyLock<Client<HttpConnector, Body>> =
    std::sync::LazyLock::new(|| {
        Client::builder(TokioExecutor::new())
            .pool_max_idle_per_host(64)
            .build_http()
    });

#[derive(Serialize, Deserialize)]
pub(super) struct LookupAnswer {
    pub(super) user_id: String,
    /// main（E448）：複製が手元で受けたログインの時刻（持ち主が古い取り込みを見分ける）
    #[serde(default)]
    pub(super) created_at_micros: Option<i64>,
}

#[derive(Deserialize)]
pub(crate) struct LookupQuery {
    hash: String,
}

fn valid_token_hash(hash: &str) -> bool {
    hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

/// 持ち主が失効させた（ログアウト・置き換えられた）token。複製の遅れで複製がまだ持っていても取り込み直さない
/// （取り消しの迂回を防ぐ、セキュリティレビューの指摘 1）。件数が大きくなったら捨てる（1 走行のログイン 2.5 万件の数倍）
static REVOKED: std::sync::LazyLock<Mutex<HashSet<String>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashSet::new()));

pub(crate) fn mark_revoked(token_hash: &str) {
    let mut revoked = REVOKED.lock().unwrap();
    if revoked.len() >= 500_000 {
        revoked.clear();
    }
    revoked.insert(token_hash.to_owned());
}

/// 問い合わせて見つからなかった token（2 秒）と、同時の問い合わせの上限（指摘 2：未知の token による増幅を抑える）
static LOOKUP_MISSES: std::sync::LazyLock<Mutex<HashMap<String, Instant>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));
static LOOKUP_PERMITS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(32);
const LOOKUP_MISS_TTL: Duration = Duration::from_secs(2);
/// E802 の 401：枠が埋まっていても即座に諦めず、枠待ちと問い合わせ（応答の本文まで）を合わせてこの上限まで待つ
/// （RTT が 300〜400ms に膨らむと 32 枠が埋まり、try_acquire の失敗が 401 になった）
const LOOKUP_DEADLINE: Duration = LINK_TIMEOUT;

#[derive(Debug, PartialEq)]
pub(super) enum LookupOutcome {
    Answered(Option<(String, Option<i64>)>),
    Busy,
}

pub(super) async fn bounded_lookup<F, Fut>(
    permits: &tokio::sync::Semaphore,
    deadline: Duration,
    ask: F,
) -> LookupOutcome
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Option<(String, Option<i64>)>>,
{
    let started = Instant::now();
    let outcome = tokio::time::timeout(deadline, async {
        let _permit = permits.acquire().await.ok()?;
        crate::phase::SESSION_LOOKUP_PERMIT.since(started);
        Some(ask().await)
    })
    .await;
    match outcome {
        Ok(Some(found)) => LookupOutcome::Answered(found),
        _ => {
            crate::phase::SESSION_LOOKUP_BUSY.since(started);
            LookupOutcome::Busy
        }
    }
}

/// 持ち主：未知の token の持ち主（利用者 ID）を地域の複製に尋ねる。どこも知らなければ None
/// 見つかれば（利用者 ID、複製でのログインの時刻）
pub(crate) async fn lookup_unknown_session(
    token_hash: &str,
) -> Option<(String, Option<chrono::DateTime<chrono::Utc>>)> {
    if SESSION_LOOKUP.is_empty() || !valid_token_hash(token_hash) {
        return None;
    }
    if REVOKED.lock().unwrap().contains(token_hash) {
        return None;
    }
    if LOOKUP_MISSES
        .lock()
        .unwrap()
        .get(token_hash)
        .is_some_and(|at| at.elapsed() < LOOKUP_MISS_TTL)
    {
        return None;
    }
    let token = LOOKUP_TOKEN.clone()?;
    let found = match bounded_lookup(&LOOKUP_PERMITS, LOOKUP_DEADLINE, || {
        lookup_replicas(&LOOKUP_HTTP, &SESSION_LOOKUP, &token, token_hash, LINK_TIMEOUT)
    })
    .await
    {
        LookupOutcome::Answered(found) => found,
        // 枠も応答も上限までに得られなかった：未着とは限らないので miss には載せない
        LookupOutcome::Busy => return None,
    };
    if found.is_none() {
        let mut misses = LOOKUP_MISSES.lock().unwrap();
        if misses.len() >= 100_000 {
            misses.retain(|_, at| at.elapsed() < LOOKUP_MISS_TTL);
        }
        misses.insert(token_hash.to_owned(), Instant::now());
    }
    // 問い合わせの間に失効していたら取り込まない
    found
        .filter(|_| !REVOKED.lock().unwrap().contains(token_hash))
        .map(|(user_id, micros)| (user_id, micros.and_then(chrono::DateTime::from_timestamp_micros)))
}

/// 各複製への問い合わせは、ヘッダだけでなく応答の本文まで含めて `per_ask` で打ち切る（本文が止まって枠を持ち続けない）
pub(super) async fn lookup_replicas(
    http: &Client<HttpConnector, Body>,
    origins: &[String],
    token: &HeaderValue,
    token_hash: &str,
    per_ask: Duration,
) -> Option<(String, Option<i64>)> {
    let asks = origins.iter().map(|origin| {
        let token = token.clone();
        async move {
            let request = Request::builder()
                .uri(format!("{origin}/_internal/session/lookup?hash={token_hash}"))
                .header(TOKEN_HEADER, token)
                .body(Body::empty())
                .ok()?;
            tokio::time::timeout(per_ask, async {
                let response = http.request(request).await.ok()?;
                if response.status() != StatusCode::OK {
                    return None;
                }
                let bytes = to_bytes(Body::new(response.into_body()), 4096).await.ok()?;
                serde_json::from_slice::<LookupAnswer>(&bytes)
                    .ok()
                    .map(|answer| (answer.user_id, answer.created_at_micros))
            })
            .await
            .ok()
            .flatten()
        }
    });
    // 知っている複製が答えたらすぐ返す（遅い・止まった別の地域の答えを待って枠を持ち続けない）
    let mut asks: futures_util::stream::FuturesUnordered<_> = asks.collect();
    while let Some(answer) = futures_util::StreamExt::next(&mut asks).await {
        if answer.is_some() {
            return answer;
        }
    }
    None
}

/// 複製：手元の写しが知っているセッションなら、その利用者 ID を返す（知らなければ 404）
pub(crate) async fn session_lookup_handler(
    headers: HeaderMap,
    Query(query): Query<LookupQuery>,
) -> Response {
    let authenticated = LOOKUP_TOKEN.as_ref().is_some_and(|token| {
        headers
            .get(TOKEN_HEADER)
            .is_some_and(|value| value.as_bytes().ct_eq(token.as_bytes()).into())
    });
    if !authenticated {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !valid_token_hash(&query.hash) {
        return StatusCode::BAD_REQUEST.into_response();
    }
    match raw_owner().and_then(|state| state.session(&query.hash)) {
        Some(session) => crate::response::json(
            StatusCode::OK,
            LookupAnswer {
                user_id: session.user_id,
                created_at_micros: Some(session.created_at.timestamp_micros()),
            },
        )
        .unwrap_or_else(IntoResponse::into_response),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

/// 複製：問い合わせの専用の待受を、優先度を上げた専用ランタイムで開く（1 プロセスで 1 回）
pub fn serve_session_lookup_from_env() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    let Some(addr) = std::env::var("ISUREAL_SESSION_LOOKUP_LISTEN")
        .ok()
        .and_then(|value| value.parse::<std::net::SocketAddr>().ok())
    else {
        return;
    };
    STARTED.call_once(|| {
        PRIORITY.spawn(async move {
            let listener = match tokio::net::TcpListener::bind(addr).await {
                Ok(listener) => listener,
                Err(err) => {
                    crate::logger::warn(&format!("session lookup listener not started on {addr}: {err}"));
                    return;
                }
            };
            let listener = axum::serve::ListenerExt::tap_io(listener, |tcp| {
                let _ = tcp.set_nodelay(true);
            });
            let app = axum::Router::new().route(
                "/_internal/session/lookup",
                axum::routing::get(session_lookup_handler),
            ).merge(crate::regional_session::router());
            if let Err(err) = axum::serve(listener, app).await {
                crate::logger::warn(&format!("session lookup listener stopped: {err}"));
            }
        });
    });
}

/// 持ち主が失効させた token か（取り込みで古いログインを当て直さない）
pub(crate) fn is_revoked(token_hash: &str) -> bool {
    REVOKED.lock().unwrap().contains(token_hash)
}
