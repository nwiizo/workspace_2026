//! Optional synchronous replication of the durable owner's read state.
//! The DB remains authoritative. No successful write bypasses a missing ACK.
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use axum::body::{Body, to_bytes};
use axum::extract::{Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;
use serde::{Deserialize, Serialize};
use sha2::Digest as _;
use subtle::ConstantTimeEq;
use tokio::sync::{RwLock, watch};

use crate::api_error::{Error, new_api_error};
use crate::state::OwnerState;
use crate::state::replication::{Change, Snapshot, enable_replica, raw_owner};

mod ack_book;
use ack_book::AckBook;
mod write_barriers;
pub(crate) mod edge;
pub(crate) mod session_lookup;
mod follower;
mod dispatch;
mod n1;
pub(crate) use n1::{N1Hold, hold_for_listener};
pub(crate) use dispatch::{dispatch, gate_holder_count, report_stalled_requests, request_stage};
use edge::{edge_ack_region, edge_user_key};
use write_barriers::WriteBarriers;
pub(crate) mod relationship_ack;
use relationship_ack::RelationshipAck;

const TOKEN_HEADER: &str = "x-isureal-replication-token";
const JOURNAL_LIMIT: usize = 8192;
const BATCH_LIMIT: usize = 512;
const MAX_BATCH_BYTES: usize = 96 * 1024 * 1024;
const SYNC_TIMEOUT: Duration = Duration::from_secs(5);
// Initialize reconnects have taken 3–7s in production. Regional authorities
// must reset durably before success; allow snapshots longer than ordinary ACKs.
const REGIONAL_INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);
/// 空の long-poll を返すまでの上限。N1 の時刻の規則では複製の鮮度（持ち主の時刻）がこの間隔で更新されるので、
/// `ISUREAL_REPLICATION_POLL_WAIT_MS` で短くする（既定 50）
static POLL_WAIT: std::sync::LazyLock<Duration> = std::sync::LazyLock::new(|| {
    Duration::from_millis(env_millis("ISUREAL_REPLICATION_POLL_WAIT_MS").unwrap_or(50))
});

fn env_millis(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok().filter(|ms| *ms > 0)
}

/// B（N1 の作り直し、tmokmss の方式）：書き込みは遅らせず、複製は「到着時刻＋FRESH_AHEAD 以降の持ち主の印」まで当ててから
/// 手元で返す。応答を受けた後に来た読み取りは到着が応答より後なので、その印を当てた複製は必ずその書き込みを含む。
/// `ISUREAL_REPLICA_FRESH_WAIT_MS`（印を待つ上限。設定があればこの方式、超えたら中継）
static FRESH_WAIT: std::sync::LazyLock<Option<Duration>> = std::sync::LazyLock::new(|| {
    env_millis("ISUREAL_REPLICA_FRESH_WAIT_MS").map(Duration::from_millis)
});

/// B：時計のずれの余裕（`ISUREAL_REPLICA_FRESH_AHEAD_US`、既定 1000µs。4 台とも Amazon Time Sync で µs 単位）
static FRESH_AHEAD_MICROS: std::sync::LazyLock<i64> = std::sync::LazyLock::new(|| {
    std::env::var("ISUREAL_REPLICA_FRESH_AHEAD_US")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(1_000)
});

/// B：到着時刻（複製の時計）＋ahead 以降の持ち主の印まで当てていれば true。
/// N1′：lag（D）があれば「到着 − D ＋ ahead」以降でよい（持ち主が asia の書き込みを D 以上保留し、D ≤ 印の片道の最小のとき）
fn marked_after(as_of_micros: Option<i64>, arrived_micros: i64, ahead_micros: i64, lag_micros: i64) -> bool {
    as_of_micros.is_some_and(|as_of| {
        as_of >= arrived_micros.saturating_sub(lag_micros).saturating_add(ahead_micros)
    })
}

/// B：持ち主が流す差分の 1 本の応答（`ISUREAL_REPLICA_STREAM=1` の複製が使う）。差分があればすぐ、無ければこの間隔で
/// 印だけの batch を流す（`ISUREAL_REPLICATION_MARK_MS`、既定 5）。poll では印が往復（約 100ms）に 1 回しか届かない
static STREAM: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var("ISUREAL_REPLICA_STREAM").as_deref() == Ok("1"));
static MARK_INTERVAL: std::sync::LazyLock<Duration> = std::sync::LazyLock::new(|| {
    Duration::from_millis(env_millis("ISUREAL_REPLICATION_MARK_MS").unwrap_or(5))
});

const LINK_TIMEOUT: Duration = Duration::from_secs(3);

/// 複製：受け取り確認を同時に送る本数の上限（`ISUREAL_REPLICATION_ACK_PIPELINE`、既定 1＝従来どおり 1 本ずつ、最大 16）。
/// 1 本ずつだと、送信中に当てた位置の ACK は前の往復（負荷時 150〜230ms）の終わりまで待ち、全複製を待つ書き込み
/// （PATCH /api/me・プロフィール画像、E861 の欧米で asia1 側 0.52〜0.79 秒）が平均で往復の半分ほど延びる。
/// 持ち主は複製ごとに最大の位置だけを残すので、待つ範囲・strict の取り決めは変わらない
static ACK_PIPELINE: std::sync::LazyLock<usize> = std::sync::LazyLock::new(|| {
    std::env::var("ISUREAL_REPLICATION_ACK_PIPELINE")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(1)
        .clamp(1, 16)
});

/// main 依頼（E469 europe1・E459 america1 の follow の止まり）：切断の後は持ち主の差分のログ（JOURNAL_LIMIT 件）から
/// 外れて写真（state 全体、最大 MAX_BATCH_BYTES）になることがある。写真は持ち主の複製・直列化・転送・解析で 3 秒を
/// 超え得るので、従来の「poll 全体を LINK_TIMEOUT」では打ち切り→出し直し（持ち主がまた state 全体を複製）を負荷の
/// 高い間ずっと繰り返す。再接続の最初の poll と大きい本体だけはこの上限まで待つ
const SNAPSHOT_TIMEOUT: Duration = Duration::from_secs(30);
/// この大きさ以上（または長さが不明）の本体は SNAPSHOT_TIMEOUT まで受け、解析は blocking のスレッドで行う
/// （1 スレッドの PRIORITY 実行系で 100MB 近い JSON を解析すると、その間はタイマーも ACK も止まる）
const LARGE_BATCH_BYTES: usize = 1024 * 1024;
/// follow が 1 回の poll の結果を待つ上限（中のヘッダ・本体の上限より長く、見張りの起こし直しより短い）
const POLL_TOTAL_TIMEOUT: Duration = Duration::from_secs(45);
/// 見張り：差分がこの時間届かなければ記録する
const STALE_WARN_AFTER: Duration = Duration::from_secs(10);
/// 見張り：follow の心拍がこの時間止まったら（PRIORITY 実行系が塞がった等）、新しい世代の follow を通常の実行系で起こす
const FOLLOW_RESTART_AFTER: Duration = Duration::from_secs(60);
const WATCH_INTERVAL: Duration = Duration::from_secs(5);

/// I1（延長戦の追加 2 時間）：複製の応答（持ち主の /_internal/state/changes）と取り込み（複製の follow）は、共有のランタイムでなく
/// 優先度を上げた専用の 1 スレッドで動かす。E168 では最終日に asia1 の CPU が飽和して ACK が遅れ、書き込みが待たされた。
/// `ISUREAL_REPLICATION_NICE`（既定 -10。CAP_SYS_NICE が無ければ 0 のまま）
static PRIORITY: std::sync::LazyLock<tokio::runtime::Handle> = std::sync::LazyLock::new(|| {
    let nice = std::env::var("ISUREAL_REPLICATION_NICE")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(-10);
    crate::lane::build_priority_runtime("isureal-repl", 1, nice)
});

/// 持ち主：`ISUREAL_REPLICATION_LISTEN`（例 192.168.1.10:8095）で、差分の応答だけを専用ランタイムの待受で受ける。
/// 複製は `ISUREAL_STATE_REPLICA_OF` をこの待受に向ける（従来の :8080 の経路も残る）。1 プロセスで 1 回だけ開く
pub fn serve_changes_from_env() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    let Some(addr) = std::env::var("ISUREAL_REPLICATION_LISTEN")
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
                    crate::logger::warn(&format!("replication listener not started on {addr}: {err}"));
                    return;
                }
            };
            // B の直し（E482 の印の待ち 85〜94ms）：stream は小さいフレーム（印は 5ms ごと）を続けて書くので、Nagle で前のデータの
            // ACK（複製は送り返さないので遅延 ACK）まで溜められ、印が往復ごとの塊で届いていた。本体の待受（server.rs）と同じく切る
            let listener = axum::serve::ListenerExt::tap_io(listener, |tcp| {
                let _ = tcp.set_nodelay(true);
            });
            let app = axum::Router::new()
                .route(
                    "/_internal/state/changes",
                    axum::routing::get(changes_handler),
                )
                .route(
                    "/_internal/state/stream",
                    axum::routing::get(stream_handler),
                )
                .route("/_internal/state/ack", axum::routing::get(ack_handler))
                .route(
                    "/_internal/session/import",
                    axum::routing::post(session_import_handler),
                );
            if let Err(err) = axum::serve(listener, app).await {
                crate::logger::warn(&format!("replication listener stopped: {err}"));
            }
        });
    });
}

/// I2（延長戦の追加 2 時間）：ログイン・ログアウトの後、その利用者の地域の複製だけが取り込むまで待つ上限
/// （`ISUREAL_REPLICATION_SESSION_ACK_MS`、未設定・0 で待たない）。地域内の次の要求で token が既知になり、持ち主への中継が要らなくなる。
/// 上限を超えたら待たない：未着の token は複製が持ち主へ中継するので、正しさは変わらない
static REGION_SESSION_ACK: std::sync::LazyLock<Option<Duration>> = std::sync::LazyLock::new(|| {
    std::env::var("ISUREAL_REPLICATION_SESSION_ACK_MS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|ms| *ms > 0)
        .map(Duration::from_millis)
});

pub(crate) async fn after_session_change(journal: &Journal, region: &str) {
    if let Some(cap) = *REGION_SESSION_ACK {
        journal.wait_region_applied(region, cap).await;
    }
}

/// C3（main）：ISUREAL_REPLICATION_ACK=none で owner は書き込みの ACK を待たない（既定 sync＝S05 のとおり待つ）。
/// none のときの read-your-writes は replica 側で守る：転送した書き込みの応答の x-isureal-state-seq をセッション
/// （Authorization）ごとに覚え、その seq を適用するまで同じセッションの地域内 GET を owner へ中継する。
fn ack_sync_from_env() -> bool {
    std::env::var("ISUREAL_REPLICATION_ACK").ok().is_none_or(|v| v != "none")
}

/// C4（main）：ISUREAL_REPLICATION_ACK=sessions で login・logout だけ ACK を待たない。未知の token の地域内 GET は owner へ中継し、
/// logout した token は recent_writes で適用まで中継するので、他セッションが観測しない session の差分は待たなくてよい。
fn ack_skip_sessions_from_env() -> bool {
    std::env::var("ISUREAL_REPLICATION_ACK").is_ok_and(|v| v == "sessions")
}

/// 延長戦 14（上位陣の構成：欧米の履歴ユーザーを地域内で返す）：ISUREAL_REPLICATION_ACK=auth で、全複製の ACK を待つのは
/// 認証を取り消す書き込み（ログアウト・退会・管理者の認定の変更）だけにする。ログインは利用者の地域の複製だけを
/// state 側で上限つきで待つ（I2、ISUREAL_REPLICATION_SESSION_ACK_MS）。投稿などそのほかの書き込みは待たない。
/// 複製が地域内で返すのは Memories だけ（ISUREAL_REPLICA_LOCAL=history）で、その認可に要るのはセッションと利用者だけなので、
/// 投稿などの差分の到着を待つ必要がない（C4 の E394 は全書き込みが全複製を待って欧米の投稿が 3.4 秒になった）
fn ack_auth_only_from_env() -> bool {
    std::env::var("ISUREAL_REPLICATION_ACK").is_ok_and(|v| v == "auth")
}

/// 取り消しで、利用者の地域の複製が取り込むまで待つ上限。
/// E547（E543：管理者の認定が 1 回目に複製の取り込み待ちの時間切れで 503、書き込みは済んでいたので再試行が 409 になり
/// ベンチが失敗と数えた）：`ISUREAL_REPLICATION_REVOKE_WAIT_MS`（既定 2000）で延ばせるようにする。
/// 届く前に成功を返さない取り決め（H2）は変えない
static REVOKE_WAIT: std::sync::LazyLock<Duration> = std::sync::LazyLock::new(|| {
    Duration::from_millis(
        std::env::var("ISUREAL_REPLICATION_REVOKE_WAIT_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(2000),
    )
});


/// 延長戦 15（アドバイザー H1〜H4・H6）：ACK=auth の書き込みが、成功を返す前に待つ相手
enum WaitScope {
    /// 利用者の地域の複製（その地域の利用者だけを地域内で返す）
    Region(String),
    /// 全複製（表示名・プロフィール画像・退会など、どの地域の履歴にも載る値）
    All,
}

struct AuthWait {
    scope: WaitScope,
    /// 上限までに届かなければ 503 にする（取り消し・利用者の変更）。投稿は再送で二重にならないよう成功のまま返す
    strict: bool,
}

fn session_region(headers: &HeaderMap) -> Option<String> {
    let state = raw_owner()?;
    let token = session_key(headers)?.strip_prefix("Bearer ")?.to_owned();
    let hash = hex::encode(sha2::Sha256::digest(token.as_bytes()));
    state.session(&hash).map(|session| session.region)
}

fn auth_wait(method: &Method, path: &str, headers: &HeaderMap, regional: bool) -> Option<AuthWait> {
    // Regional tokens need not exist in the owner's session map, and a moved
    // user's authority stays in their original region. Never infer the audience
    // of user-status changes from that map or the user's current region.
    if regional
        && ((*method == Method::POST && path == "/api/me/account-deletion")
            || path.starts_with("/api/admin/users/"))
    {
        return Some(AuthWait {
            scope: WaitScope::All,
            strict: true,
        });
    }
    // E431：退会を全複製で待つと応答まで 1.3〜1.7 秒かかり、その間に同じ利用者が張り直した通知の購読が asia1 で 401 に
    // なった（確定済みで token が無効）。退会と管理者の操作は、その利用者の地域の複製だけを待つ（複製は自分の地域の利用者
    // だけを地域内で返すので、取り消しの正しさは同じ）
    let (scope, strict) = if *method == Method::POST
        && (path == "/api/auth/logout" || path == "/api/me/account-deletion")
    {
        (WaitScope::Region(session_region(headers)?), true)
    } else if let Some(rest) = path.strip_prefix("/api/admin/users/") {
        let user_id = rest.split('/').next()?;
        let region = raw_owner()?.user(user_id)?.region;
        (WaitScope::Region(region), true)
    } else if (*method == Method::PATCH && path == "/api/me") || path == "/api/me/profile-image" {
        // 走行中に登録した利用者の書き込みだけ、処理の後にハンドラの印で本人の地域に絞る（dispatch）
        (WaitScope::All, true)
    } else if is_post_write(method, path) {
        (WaitScope::Region(session_region(headers)?), false)
    } else {
        return None;
    };
    Some(AuthWait { scope, strict })
}

/// 走行中に登録した利用者の PATCH /api/me（地域を変えない）・最初の profile-image のハンドラが付ける印。
/// dispatch は ISUREAL_FRESH_USER_WAIT=region のとき、待つ複製を全部から本人の地域のものだけに絞る（strict は保つ）
#[derive(Clone)]
pub(crate) struct FreshUserWrite {
    region: String,
}

/// 応答に「走行中に登録した利用者の、本人の地域だけを待てばよい書き込み」の印を付ける
pub(crate) fn mark_fresh_user_write(response: &mut Response, region: String) {
    response.extensions_mut().insert(FreshUserWrite { region });
}

/// history でも B（all・seq）でも有効。他の地域の複製が返す読み（me・users・feeds・posts）は到着後の印で鮮度を守り、
/// 印なしで返す履歴の読み（Memories・export・login）は本人（自分の地域の利用者）の分だけで、その地域の複製は待つ。
/// 画像は複製が手元で返さず持ち主へ中継する。走行中に登録した利用者の表示名・最初の画像は、他地域へは印つきの読みか中継で届く
static FRESH_USER_WAIT: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var("ISUREAL_FRESH_USER_WAIT").is_ok_and(|v| v == "region"));

/// 印がある strict な全複製の待ちだけを、本人の地域に絞る（取り消し・地域の変更・退会の待ちは触らない）
fn narrow_fresh_wait(wait: Option<AuthWait>, fresh: Option<&FreshUserWrite>, enabled: bool) -> Option<AuthWait> {
    match (wait, fresh) {
        (Some(wait), Some(fresh)) if enabled && wait.strict && matches!(wait.scope, WaitScope::All) => {
            Some(AuthWait { scope: WaitScope::Region(fresh.region.clone()), strict: true })
        }
        (wait, _) => wait,
    }
}

/// 投稿の作成・変更・削除（`auth_wait` が利用者の地域の複製を非 strict で待つ書き込み）
fn is_post_write(method: &Method, path: &str) -> bool {
    (*method == Method::POST && path == "/api/posts")
        || ((*method == Method::PATCH || *method == Method::DELETE)
            && path.starts_with("/api/posts/")
            && path.matches('/').count() == 3)
}

/// 処理の後に `session_region` を引き直すために、要求の認証の見出しだけを写す
fn session_headers(headers: &HeaderMap) -> HeaderMap {
    let mut copied = HeaderMap::new();
    if let Some(value) = headers.get(header::AUTHORIZATION) {
        copied.insert(header::AUTHORIZATION, value.clone());
    }
    copied
}

/// 延長戦 15（H1）：以前のセッションを置き換えたログインは、利用者の地域の複製が古い token を外すまで待つ。
/// 届かなければ false（呼び出し側が 503 にする）。ACK=auth でなければ待たない
pub(crate) async fn after_login_replaced(journal: &Journal, region: &str) -> bool {
    !journal.ack_auth_only || journal.wait_region_applied(region, *REVOKE_WAIT).await
}

#[cfg(test)]
fn revokes_auth(path: &str) -> bool {
    path == "/api/auth/logout"
        || path == "/api/me/account-deletion"
        || path.starts_with("/api/admin/users/")
}

fn session_key(headers: &HeaderMap) -> Option<String> {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .filter(|v| !v.is_empty())
        .map(str::to_owned)
}

#[derive(Clone, Default, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Cursor {
    #[serde(default)]
    pub epoch: String,
    #[serde(default)]
    pub seq: u64,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Batch {
    pub cursor: Cursor,
    pub from: u64,
    pub snapshot: Option<Snapshot>,
    pub changes: Vec<(u64, Change)>,
    /// 延長戦 15：履歴の複製向けに、要る差分（セッション・利用者・件数・投稿）だけを送った batch。番号は飛ぶ
    #[serde(default)]
    pub filtered: bool,
    /// N1（時刻の規則）：持ち主がこの時刻（マイクロ秒、持ち主の時計）までに追記した差分を欠けなく含むなら Some。
    /// 上限（BATCH_LIMIT）で切った batch は途中までなので None
    #[serde(default)]
    pub as_of_micros: Option<i64>,
    /// The owner waits for every replica before acknowledging successful writes.
    /// Old owners omit this field; sequence-based reads must then use the owner.
    #[serde(default)]
    pub synchronous_writes: bool,
    /// Regional authorities may use ACK=auth only when user changes and dataset
    /// resets wait strictly for all replicas. Does not permit sequence reads.
    #[serde(default)]
    pub synchronous_user_auth: bool,
    /// Opaque collection generation from the blob service. Only the blob
    /// service can validate it; stale replication cannot authorize a shortcut.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blob_gc_nonce: Option<String>,
}

impl Batch {
    pub(crate) fn validate(&self, current: &Cursor) -> anyhow::Result<()> {
        if self.snapshot.is_some() {
            ensure!(
                self.cursor.epoch != current.epoch || self.cursor.seq >= current.seq,
                "snapshot sequence regressed"
            );
            ensure!(
                self.from == self.cursor.seq && self.changes.is_empty(),
                "invalid snapshot boundary"
            );
        } else {
            ensure!(
                self.cursor.epoch == current.epoch && self.from == current.seq,
                "replication epoch or boundary mismatch"
            );
            if self.filtered {
                // 絞った batch：番号は増える順で、範囲（current, cursor]に収まる
                let mut seq = current.seq;
                for (next, _) in &self.changes {
                    ensure!(*next > seq, "replication sequence regressed");
                    seq = *next;
                }
                ensure!(
                    seq <= self.cursor.seq && self.cursor.seq >= current.seq,
                    "replication batch out of range"
                );
            } else {
                let mut seq = current.seq;
                for (next, _) in &self.changes {
                    seq = seq
                        .checked_add(1)
                        .context("replication sequence exhausted")?;
                    ensure!(*next == seq, "replication sequence gap");
                }
                ensure!(seq == self.cursor.seq, "replication batch incomplete");
            }
        }
        ensure!(!self.cursor.epoch.is_empty(), "empty replication epoch");
        Ok(())
    }
}

struct Log {
    cursor: Cursor,
    changes: VecDeque<(u64, Change)>,
    acks: HashMap<String, Option<u64>>,
    healthy: bool,
    /// A removed friendship or changed user region can hide an old reader from
    /// a later two-hop scan. Apply these changes everywhere before narrowing ACKs.
    audience_barrier: u64,
}

pub(crate) struct Journal {
    /// A1：複製の名前 → 地域（取り消しは利用者の地域の複製をすべて待つ）
    regions: HashMap<String, String>,
    log: Mutex<Log>,
    changed: watch::Sender<u64>,
    token: HeaderValue,
    requests: RwLock<()>,
    ack_sync: bool,
    ack_skip_sessions: bool,
    ack_auth_only: bool,
}

fn token_from_env() -> anyhow::Result<HeaderValue> {
    let token = std::env::var("ISUREAL_REPLICATION_TOKEN")
        .context("replication requires ISUREAL_REPLICATION_TOKEN")?;
    ensure!(
        token.len() >= 32,
        "replication token must have at least 32 bytes"
    );
    HeaderValue::try_from(token).context("invalid replication token header")
}

impl Journal {
    pub(crate) fn from_env() -> anyhow::Result<Option<Self>> {
        let names = std::env::var("ISUREAL_STATE_REPLICAS").unwrap_or_default();
        if names.is_empty() {
            return Ok(None);
        }
        ensure!(
            crate::config::state_owner_wanted(),
            "state replicas require a single state owner"
        );
        // A1：「名前:地域」で複製の地域を分けられる（例 europe,america,asia2:asia）。地域を書かなければ名前が地域
        let replicas = parse_replicas(&names)?;
        crate::regional_session::validate_replica_regions(replicas.iter().map(|(_, region)| region.as_str()))?;
        let mut journal = Self::new(replicas.iter().map(|(name, _)| name.clone()), token_from_env()?);
        journal.regions = replicas.into_iter().collect();
        Ok(Some(journal))
    }

    fn new(names: impl IntoIterator<Item = String>, token: HeaderValue) -> Self {
        let names: Vec<String> = names.into_iter().collect();
        Self {
            regions: names.iter().map(|name| (name.clone(), name.clone())).collect(),
            log: Mutex::new(Log {
                cursor: Cursor {
                    epoch: uuid::Uuid::new_v4().to_string(),
                    seq: 0,
                },
                changes: VecDeque::new(),
                acks: names.into_iter().map(|name| (name, None)).collect(),
                healthy: true,
                audience_barrier: 0,
            }),
            changed: watch::channel(0).0,
            token,
            requests: RwLock::new(()),
            ack_sync: ack_sync_from_env(),
            ack_skip_sessions: ack_skip_sessions_from_env(),
            ack_auth_only: ack_auth_only_from_env(),
        }
    }

    pub(crate) fn publish(&self, change: Change) {
        let barrier = matches!(change, Change::User { .. });
        self.publish_with_audience_barrier(change, barrier);
    }

    pub(crate) fn publish_with_audience_barrier(&self, change: Change, barrier: bool) {
        let mut log = self.log.lock().unwrap();
        log.cursor.seq = log
            .cursor
            .seq
            .checked_add(1)
            .expect("replication sequence exhausted");
        let seq = log.cursor.seq;
        if barrier {
            log.audience_barrier = seq;
        }
        log.changes.push_back((seq, change));
        if log.changes.len() > JOURNAL_LIMIT {
            log.changes.pop_front();
        }
        self.changed.send_modify(|v| *v = v.wrapping_add(1));
    }

    pub(crate) fn reset(&self) {
        let mut log = self.log.lock().unwrap();
        log.cursor = Cursor {
            epoch: uuid::Uuid::new_v4().to_string(),
            seq: 0,
        };
        log.changes.clear();
        log.acks.values_mut().for_each(|ack| *ack = None);
        log.healthy = true;
        log.audience_barrier = 0;
        self.changed.send_modify(|v| *v = v.wrapping_add(1));
    }

    pub(crate) fn disable(&self) {
        self.log.lock().unwrap().healthy = false;
        self.changed.send_modify(|v| *v = v.wrapping_add(1));
    }

    fn cursor(&self) -> Cursor {
        self.log.lock().unwrap().cursor.clone()
    }

    /// census：差分のログに持っている件数
    pub(crate) fn len(&self) -> usize {
        self.log.lock().unwrap().changes.len()
    }

    /// 先読みの poll（noack）用：既知の複製で、未来の位置でないかだけを確かめる（ACK は数えない）
    fn knows(&self, name: &str, cursor: &Cursor) -> bool {
        let log = self.log.lock().unwrap();
        log.acks.contains_key(name)
            && !(cursor.epoch == log.cursor.epoch && cursor.seq > log.cursor.seq)
    }

    fn acknowledge(&self, name: &str, cursor: &Cursor) -> bool {
        let mut log = self.log.lock().unwrap();
        if !log.acks.contains_key(name)
            || (cursor.epoch == log.cursor.epoch && cursor.seq > log.cursor.seq)
        {
            return false;
        }
        // An old epoch must be able to poll for a new snapshot, even if its
        // sequence exceeds the reset sequence. Only current-epoch ACKs count.
        if cursor.epoch == log.cursor.epoch {
            let ack = log.acks.get_mut(name).unwrap();
            // An unchanged ACK must not wake the other idle poll in a loop.
            // None -> Some(0) still matters for the initial snapshot barrier.
            if ack.is_none_or(|seq| cursor.seq > seq) {
                *ack = Some(cursor.seq);
                self.changed.send_modify(|v| *v = v.wrapping_add(1));
            }
        }
        true
    }

    pub(crate) fn batch(
        &self,
        cursor: &Cursor,
        history: bool,
        snapshot: impl FnOnce() -> Snapshot,
    ) -> Option<Batch> {
        let log = self.log.lock().unwrap();
        if !log.healthy {
            return None;
        }
        let oldest = log
            .changes
            .front()
            .map_or(log.cursor.seq, |(seq, _)| seq - 1);
        if cursor.epoch != log.cursor.epoch || cursor.seq < oldest || cursor.seq > log.cursor.seq {
            return Some(Batch {
                cursor: log.cursor.clone(),
                from: log.cursor.seq,
                snapshot: Some(snapshot()),
                changes: Vec::new(),
                filtered: false,
                as_of_micros: Some(chrono::Utc::now().timestamp_micros()),
                synchronous_writes: self.synchronous_reads(),
                synchronous_user_auth: self.regional_auth_sync(),
                blob_gc_nonce: crate::image_blob::gc_nonce_for_replication(),
            });
        }
        // E828（main、E827 の perf：この走査が asia1 の最終盤の CPU の 2.9%。stream の印は 5ms ごと×複製 2 台で呼ばれ、追いついていても
        // 最大 8,192 件を先頭からなめていた）：ログは seq の昇順なので、二分探索で開始位置を求める
        let start = log.changes.partition_point(|(seq, _)| *seq <= cursor.seq);
        let window: Vec<&(u64, Change)> = log.changes.range(start..).take(BATCH_LIMIT).collect();
        let seq = window.last().map_or(cursor.seq, |(seq, _)| *seq);
        // N1：最新の位置まで含む batch だけが「この時刻まで欠けなし」を名乗れる（ログの lock の中で時刻を取る）
        let as_of_micros = (seq == log.cursor.seq).then(|| chrono::Utc::now().timestamp_micros());
        // 延長戦 15：履歴の複製へは要る差分だけを複製・直列化する（日の切り替わりの投稿期間・通知の大きい差分を送らない）
        let changes: Vec<_> = window
            .into_iter()
            .filter(|(_, change)| !history || change.for_history())
            .cloned()
            .collect();
        Some(Batch {
            cursor: Cursor {
                epoch: log.cursor.epoch.clone(),
                seq,
            },
            from: cursor.seq,
            snapshot: None,
            changes,
            filtered: history,
            as_of_micros,
            synchronous_writes: self.synchronous_reads(),
            synchronous_user_auth: self.regional_auth_sync(),
            blob_gc_nonce: crate::image_blob::gc_nonce_for_replication(),
        })
    }

    fn synchronous_reads(&self) -> bool {
        self.ack_sync && !self.ack_auth_only && !self.ack_skip_sessions
    }

    fn regional_auth_sync(&self) -> bool {
        self.ack_auth_only && crate::regional_session::owner_configured()
    }

    /// I2：名前の複製（地域）だけが現在の位置まで取り込むのを、上限まで待つ（その地域の複製が無ければ待たない）
    /// 延長戦 15（アドバイザー H2）：届いたら true。上限まで届かなければ false（取り消しを成功として返さない判断に使う）。
    /// その地域の複製が無い・持ち主が無効・世代が変わったときは、待つ相手が無いので true
    async fn wait_region_applied(&self, region: &str, cap: Duration) -> bool {
        // A1：その地域の複製（europe・america は名前＝地域、asia2 は asia）をすべて待つ。無ければ待たない
        let names: Vec<&String> = self
            .regions
            .iter()
            .filter(|(_, replica_region)| replica_region.as_str() == region)
            .map(|(name, _)| name)
            .collect();
        if names.is_empty() {
            return true;
        }
        let target = self.cursor();
        let mut changed = self.changed.subscribe();
        let wait = async {
            loop {
                {
                    let log = self.log.lock().unwrap();
                    if !log.healthy || log.cursor.epoch != target.epoch {
                        return;
                    }
                    let applied = names.iter().all(|name| match log.acks.get(name.as_str()) {
                        None => true,
                        Some(ack) => ack.is_some_and(|seq| seq >= target.seq),
                    });
                    if applied {
                        return;
                    }
                }
                if changed.changed().await.is_err() {
                    return;
                }
            }
        };
        tokio::time::timeout(cap, wait).await.is_ok()
    }

    async fn wait_applied(&self, target: &Cursor) -> anyhow::Result<()> {
        self.wait_applied_scope(target, None, false).await
    }

    async fn wait_owner_session(&self, target: &Cursor) -> anyhow::Result<()> {
        self.wait_applied_scope(target, Some(RelationshipAck::ASIA), false).await
    }

    async fn wait_applied_scope(
        &self, target: &Cursor, scope: Option<RelationshipAck>, audience_barrier: bool,
    ) -> anyhow::Result<()> {
        self.wait_applied_scope_for(target, scope, audience_barrier, SYNC_TIMEOUT)
            .await
    }

    async fn wait_applied_scope_for(
        &self,
        target: &Cursor,
        scope: Option<RelationshipAck>,
        audience_barrier: bool,
        timeout: Duration,
    ) -> anyhow::Result<()> {
        let mut changed = self.changed.subscribe();
        let wait = async {
            loop {
                {
                    let log = self.log.lock().unwrap();
                    ensure!(
                        log.healthy && log.cursor.epoch == target.epoch,
                        "state owner changed or disabled"
                    );
                    if log
                        .acks
                        .iter()
                        .all(|(name, ack)| {
                            let required = if scope.is_none_or(|scope|
                                scope.needs(self.regions.get(name).map(String::as_str))) {
                                target.seq
                            } else if audience_barrier {
                                log.audience_barrier.min(target.seq)
                            } else {
                                return true;
                            };
                            ack.is_some_and(|seq| seq >= required)
                        })
                    {
                        return Ok(());
                    }
                }
                changed
                    .changed()
                    .await
                    .context("replication notifier closed")?;
            }
        };
        tokio::time::timeout(timeout, wait)
            .await
            .context("replica acknowledgement timed out")?
    }

}

/// A1：`ISUREAL_STATE_REPLICAS` の「名前」または「名前:地域」を読む（名前の重複・不正は拒む）
fn parse_replicas(spec: &str) -> anyhow::Result<Vec<(String, String)>> {
    let replicas: Vec<(String, String)> = spec
        .split(',')
        .map(|entry| match entry.split_once(':') {
            Some((name, region)) => (name.to_owned(), region.to_owned()),
            None => (entry.to_owned(), entry.to_owned()),
        })
        .collect();
    ensure!(
        replicas
            .iter()
            .all(|(name, region)| valid_replica_id(name) && valid_replica_id(region)),
        "invalid replica identifier"
    );
    ensure!(
        replicas.iter().map(|(name, _)| name).collect::<HashSet<_>>().len() == replicas.len(),
        "duplicate replica identifier"
    );
    Ok(replicas)
}

fn valid_replica_id(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 32
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[derive(Deserialize)]
pub(crate) struct Poll {
    replica: String,
    #[serde(default)]
    epoch: String,
    #[serde(default)]
    seq: u64,
    /// 延長戦 15：`history` なら要る差分だけを送る（ISUREAL_REPLICA_LOCAL=history の複製が付ける）
    #[serde(default)]
    scope: String,
    /// 延長戦 15：先読みの poll。ACK に数えない
    #[serde(default)]
    noack: bool,
}

/// ISUREAL_REPLICA_LOCAL=history：複製が地域内で返すのは履歴（Memories・export）だけで、差分も履歴に要る分だけを受ける
static HISTORY_ONLY: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
    std::env::var("ISUREAL_REPLICA_LOCAL").is_ok_and(|v| matches!(v.as_str(), "history" | "all" | "seq"))
});

/// N1：ISUREAL_REPLICA_LOCAL=all は、history の機能（履歴・初期画像・手元のログイン）に加えて、読み取り系（me・users・
/// posting-window・posts・feeds）も手元で返す。差分は絞らずに全部受ける
static FULL_READS: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var("ISUREAL_REPLICA_LOCAL").is_ok_and(|v| v == "all" || v == "seq"));

/// Sequence-based reads require a synchronous owner, a complete replica, and the
/// user's last successful write. Asynchronous local sessions are disabled.
static SEQ_READS: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var("ISUREAL_REPLICA_LOCAL").as_deref() == Ok("seq"));

/// A full local read must not fall back to the edge's initial-data PostgreSQL.
/// Handlers return a private marker; dispatch retries the GET against the owner.
pub(crate) fn guard_read_sql_fallback() -> Result<(), Error> {
    if *FULL_READS {
        Err(Error::ReadFromOwner)
    } else {
        Ok(())
    }
}

/// 履歴の要求で複製がまだ知らない token を、中継する前に待つ上限（中継は往復 100ms 以上かかる）
static HISTORY_SESSION_WAIT: std::sync::LazyLock<Duration> = std::sync::LazyLock::new(|| {
    // M1: 同地域の複製では短く待って持ち主へ中継する。既定は欧米の従来値。
    Duration::from_millis(
        std::env::var("ISUREAL_HISTORY_SESSION_WAIT_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(300)
            .min(300),
    )
});

/// 履歴（Memories・export・初期の画像）を地域内で返す複製の鮮度：最後に差分を受けてからこの時間以内
const HISTORY_FRESH: Duration = Duration::from_secs(1);

/// 本体の受け取りの上限：大きい（写真）か長さが不明、または再接続の最初の poll なら SNAPSHOT_TIMEOUT
fn body_timeout(len: Option<usize>, patient: bool) -> Duration {
    if patient || len.is_none_or(|len| len >= LARGE_BATCH_BYTES) {
        SNAPSHOT_TIMEOUT
    } else {
        LINK_TIMEOUT
    }
}

/// 差分の poll の応答を受けて解析する。ヘッダは `patient` なら SNAPSHOT_TIMEOUT・それ以外は LINK_TIMEOUT、本体は
/// `body_timeout`。大きい本体の解析は blocking のスレッドで（follow の実行系のタイマー・ACK を止めない）
async fn fetch_batch(
    http: &Client<HttpConnector, Body>,
    request: Request,
    patient: bool,
) -> anyhow::Result<Batch> {
    let head_timeout = if patient {
        SNAPSHOT_TIMEOUT
    } else {
        LINK_TIMEOUT
    };
    let response = tokio::time::timeout(head_timeout, http.request(request))
        .await
        .map_err(|_| anyhow::anyhow!("replication link timed out (head, patient={patient})"))?
        .context("replication transport failed")?;
    ensure!(
        response.status().is_success(),
        "replication poll failed: {}",
        response.status()
    );
    let len = response
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok()?.parse::<usize>().ok());
    let bytes = tokio::time::timeout(
        body_timeout(len, patient),
        to_bytes(Body::new(response.into_body()), MAX_BATCH_BYTES),
    )
    .await
    .map_err(|_| anyhow::anyhow!("replication link timed out (body, len={len:?})"))??;
    parse_batch(bytes).await
}

/// batch の JSON を読む。大きいもの（写真）は blocking のスレッドで（follow の実行系のタイマー・ACK を止めない）
async fn parse_batch(bytes: bytes::Bytes) -> anyhow::Result<Batch> {
    if bytes.len() < LARGE_BATCH_BYTES {
        return serde_json::from_slice(&bytes).context("invalid replication batch");
    }
    let started = Instant::now();
    let batch = tokio::task::spawn_blocking(move || serde_json::from_slice::<Batch>(&bytes))
        .await
        .context("replication batch parser failed")?
        .context("invalid replication batch")?;
    crate::phase::REPLICA_LARGE_BATCH.since(started);
    Ok(batch)
}

/// B：stream のフレーム（長さ u32 big endian＋batch の JSON）
fn encode_frame(json: &[u8]) -> bytes::Bytes {
    let mut frame = Vec::with_capacity(4 + json.len());
    frame.extend_from_slice(&(json.len() as u32).to_be_bytes());
    frame.extend_from_slice(json);
    frame.into()
}

/// B：届いた chunk を溜め、完全なフレームを 1 つずつ取り出す
#[derive(Default)]
struct FrameReader {
    buf: bytes::BytesMut,
}

impl FrameReader {
    fn push(&mut self, chunk: &[u8]) -> anyhow::Result<()> {
        self.buf.extend_from_slice(chunk);
        ensure!(
            self.buf.len() <= MAX_BATCH_BYTES + 4 || self.frame_len().is_some_and(|len| len <= MAX_BATCH_BYTES),
            "replication stream frame too large"
        );
        Ok(())
    }

    fn frame_len(&self) -> Option<usize> {
        let head: [u8; 4] = self.buf.get(..4)?.try_into().ok()?;
        Some(u32::from_be_bytes(head) as usize)
    }

    fn next_frame(&mut self) -> anyhow::Result<Option<bytes::Bytes>> {
        let Some(len) = self.frame_len() else {
            return Ok(None);
        };
        ensure!(len <= MAX_BATCH_BYTES, "replication stream frame too large");
        if self.buf.len() < 4 + len {
            return Ok(None);
        }
        let mut frame = self.buf.split_to(4 + len);
        Ok(Some(frame.split_off(4).freeze()))
    }
}

/// B：持ち主の stream。差分があればすぐ、無ければ MARK_INTERVAL ごとに印だけの batch（as_of 付き）を流す。
/// 本体は受け手が読んだ分だけ作る（unfold）ので、遅い複製の分を溜め込まない。写真の直列化は blocking のスレッドで
pub(crate) async fn stream_handler(
    headers: HeaderMap,
    Query(poll): Query<Poll>,
) -> Result<Response, Error> {
    let state = raw_owner().ok_or_else(unavailable)?;
    let journal = state.journal().ok_or_else(unavailable)?;
    let authenticated = headers
        .get(TOKEN_HEADER)
        .is_some_and(|value| value.as_bytes().ct_eq(journal.token.as_bytes()).into());
    if !authenticated {
        return Err(new_api_error(StatusCode::FORBIDDEN, "forbidden"));
    }
    let cursor = Cursor {
        epoch: poll.epoch,
        seq: poll.seq,
    };
    // 開いた位置は複製が当て済みなので ACK に数える（poll の非 noack と同じ）
    if !journal.acknowledge(&poll.replica, &cursor) {
        return Err(new_api_error(
            StatusCode::BAD_REQUEST,
            "invalid_replica_cursor",
        ));
    }
    let history = poll.scope == "history";
    let start: (Option<Cursor>, Option<Instant>) = (Some(cursor), None);
    let frames = futures_util::stream::unfold(start, move |(cursor, yielded)| async move {
        if let Some(yielded) = yielded {
            crate::phase::REPLICA_STREAM_PULL_GAP.since(yielded);
        }
        let cursor = cursor?;
        let state = raw_owner()?;
        let journal = state.journal()?;
        let mut changed = journal.changed.subscribe();
        if journal.cursor() == cursor {
            let _ = tokio::time::timeout(*MARK_INTERVAL, changed.changed()).await;
        }
        let built = Instant::now();
        let batch = state.replication_batch(&cursor, history)?;
        let next = batch.cursor.clone();
        let json = if batch.snapshot.is_some() {
            tokio::task::spawn_blocking(move || serde_json::to_vec(&batch))
                .await
                .ok()?
                .ok()?
        } else {
            serde_json::to_vec(&batch).ok()?
        };
        let frame = encode_frame(&json);
        crate::phase::REPLICA_STREAM_BUILD.since(built);
        Some((
            Ok::<_, std::io::Error>(frame),
            (Some(next), Some(Instant::now())),
        ))
    });
    let mut response = Response::new(Body::from_stream(frames));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// 持ち主の書き込みの応答に付く位置（x-isureal-state-epoch・seq）
fn response_cursor(headers: &HeaderMap) -> Option<Cursor> {
    let epoch = headers
        .get("x-isureal-state-epoch")
        .and_then(|v| v.to_str().ok())
        .filter(|epoch| !epoch.is_empty())?;
    let seq = headers
        .get("x-isureal-state-seq")
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())?;
    Some(Cursor { epoch: epoch.to_owned(), seq })
}



/// 手元の初期データで画像を引いた結果（`Replica::initial_image_row`）。初期データは走行中に変わらないので覚える
#[derive(Debug, PartialEq)]
enum InitialImageRow {
    /// 削除されていない投稿の画像
    Post { post_id: String, author_id: String },
    /// 投稿の画像ではなく、現在の RealMoji の画像
    Realmoji {
        post_id: String,
        reactor_id: String,
        author_id: String,
    },
    /// どちらでもない（プロフィール画像の判定へ進む）
    Neither,
}

/// 覚える行の上限（初期の画像の数より大きい。超えたら覚えずに毎回 SQL）
const INITIAL_ROWS_MAX: usize = 1 << 20;

/// E504：初期の RealMoji の画像の判定（`Replica::initial_realmoji`）
enum InitialRealmoji {
    /// 行はあるが走行中に見えなくなったか不明（中継する）
    Hidden,
    /// 見える。署名の鍵は反応した人のもの
    Visible {
        reactor_id: String,
        secret_key_hash: String,
    },
}

static RECENT_IMAGES: std::sync::LazyLock<Mutex<crate::image_cache::RecentBodies>> =
    std::sync::LazyLock::new(|| {
        let mb: usize = std::env::var("ISUREAL_REPLICA_IMAGE_MB")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0);
        Mutex::new(crate::image_cache::RecentBodies::new(
            mb.saturating_mul(1024 * 1024),
        ))
    });

/// 写しにする本体の上限（これより大きい本体は毎回中継）
const RECENT_IMAGE_MAX_BYTES: usize = 8 * 1024 * 1024;

/// 写しで返す種類。持ち主のメモリの経路（現在の投稿・プロフィール画像）が返す種類と同じものだけを覚える
const RECENT_IMAGE_TYPE: &str = "image/jpeg";

/// 署名付きの画像 URL の `exp`・`sig` を、image_api と同じ書式の検査で読む。期限切れ・書式違い・ほかの引数は None
/// （持ち主へ中継し、403 と失敗ログは asia1 が出す）
fn signed_image_query(query: Option<&str>) -> Option<(i64, [u8; 32])> {
    let (mut exp, mut sig) = (None, None);
    for pair in query?.split('&') {
        match pair.split_once('=') {
            Some(("exp", value)) if exp.is_none() => exp = Some(value),
            Some(("sig", value)) if sig.is_none() => sig = Some(value),
            _ => return None,
        }
    }
    // 既存の image_api と同じ書式の検査（先頭の 0 などは従来の経路へ）
    let exp = crate::image_signature::canonical_exp(exp?)?;
    if exp <= chrono::Utc::now().timestamp() {
        return None;
    }
    Some((exp, crate::image_signature::decode_signature(sig?)?))
}

/// 延長戦 15b：欧米の複製が手元で受けたログイン・ログアウトを、持ち主（asia1）へ届ける 1 件
#[derive(Serialize, Deserialize)]
pub(crate) struct SessionImport {
    logout: bool,
    user_id: String,
    token_hash: String,
    /// main（E448）：複製が手元で受けた時刻（マイクロ秒）。持ち主はこれより新しい別の token が有効なら古いログインとして捨てる
    #[serde(default)]
    created_at_micros: Option<i64>,
}

/// main（E448）：届けは複数件をまとめて送る（1 件ずつの直列では走行中に 15% しか届かなかった）。1 件の形も受ける
#[derive(Deserialize)]
#[serde(untagged)]
pub(crate) enum SessionImportBody {
    Many(Vec<SessionImport>),
    One(SessionImport),
}

/// 1 回の届けに載せる上限
const IMPORT_BATCH_MAX: usize = 512;

/// ISUREAL_REPLICA_SESSIONS=local：履歴の複製が、自分の地域の利用者のログイン・ログアウトを手元で受ける
static LOCAL_SESSIONS: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
    std::env::var("ISUREAL_REPLICA_SESSIONS").is_ok_and(|v| v == "local")
});

/// 持ち主へ届ける列（1 本。ログイン→ログアウトの順を崩さない）
static IMPORTS: std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<SessionImport>> =
    std::sync::OnceLock::new();

pub(crate) fn local_sessions() -> bool {
    *HISTORY_ONLY && *LOCAL_SESSIONS && !*SEQ_READS
        && !crate::regional_session::local_configured() && IMPORTS.get().is_some()
}

pub(crate) fn import_session(logout: bool, user_id: &str, token_hash: &str) {
    if let Some(queue) = IMPORTS.get() {
        let _ = queue.send(SessionImport {
            logout,
            user_id: user_id.to_owned(),
            token_hash: token_hash.to_owned(),
            created_at_micros: Some(chrono::Utc::now().timestamp_micros()),
        });
    }
}

/// 持ち主：複製から届いたログイン・ログアウトを、届いた順に asia1 の追記ログに書いて当てる。
/// main（E448）：ログインは取り込み専用の処理（`import_login`）で当てる。地域の複製の適用を待たない（送ってきた複製自身が
/// 手元で当て済み）。取り消し済みの token と、より新しい別の token が有効な利用者の古いログインは捨てる（遅れて届いた古い
/// ログインが、問い合わせで先に取り込んだ新しい token を置き換えて取り消していた＝E448 の欧米の Memories 401）
pub(crate) async fn session_import_handler(
    headers: HeaderMap,
    axum::Json(body): axum::Json<SessionImportBody>,
) -> Result<Response, Error> {
    let state = raw_owner().ok_or_else(unavailable)?;
    let journal = state.journal().ok_or_else(unavailable)?;
    let authenticated = headers
        .get(TOKEN_HEADER)
        .is_some_and(|value| value.as_bytes().ct_eq(journal.token.as_bytes()).into());
    if !authenticated {
        return Err(new_api_error(StatusCode::FORBIDDEN, "forbidden"));
    }
    let log = crate::session_log::log().ok_or_else(unavailable)?;
    let imports = match body {
        SessionImportBody::Many(imports) => imports,
        SessionImportBody::One(import) => vec![import],
    };
    for import in imports {
        if import.logout {
            state
                .logout_with_log(log, &import.user_id, &import.token_hash)
                .await?;
        } else {
            let created_at = import
                .created_at_micros
                .and_then(chrono::DateTime::from_timestamp_micros);
            state
                .import_login(log, &import.user_id, &import.token_hash, created_at)
                .await?;
        }
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}


/// 延長戦 15：複製が差分を当てた直後に送る受け取り確認（次の poll に載せると往復の半分だけ遅れる。
/// 取り消しの待ち＝欧米のログアウト 0.55〜0.59 秒の一部）。poll と同じ認証・同じ acknowledge
pub(crate) async fn ack_handler(
    headers: HeaderMap,
    Query(poll): Query<Poll>,
) -> Result<Response, Error> {
    let state = raw_owner().ok_or_else(unavailable)?;
    let journal = state.journal().ok_or_else(unavailable)?;
    let authenticated = headers
        .get(TOKEN_HEADER)
        .is_some_and(|value| value.as_bytes().ct_eq(journal.token.as_bytes()).into());
    if !authenticated {
        return Err(new_api_error(StatusCode::FORBIDDEN, "forbidden"));
    }
    let cursor = Cursor {
        epoch: poll.epoch,
        seq: poll.seq,
    };
    if !journal.acknowledge(&poll.replica, &cursor) {
        return Err(new_api_error(
            StatusCode::BAD_REQUEST,
            "invalid_replica_cursor",
        ));
    }
    Ok(StatusCode::NO_CONTENT.into_response())
}

pub(crate) async fn changes_handler(
    headers: HeaderMap,
    Query(poll): Query<Poll>,
) -> Result<Response, Error> {
    let state = raw_owner().ok_or_else(unavailable)?;
    let journal = state.journal().ok_or_else(unavailable)?;
    let authenticated = headers
        .get(TOKEN_HEADER)
        .is_some_and(|value| value.as_bytes().ct_eq(journal.token.as_bytes()).into());
    if !authenticated {
        return Err(new_api_error(StatusCode::FORBIDDEN, "forbidden"));
    }
    let cursor = Cursor {
        epoch: poll.epoch,
        seq: poll.seq,
    };
    // 延長戦 15：先読みの poll（noack）は、まだ当てていない位置から出すので ACK に数えない（ACK は /ack で届く）
    let valid = if poll.noack {
        journal.knows(&poll.replica, &cursor)
    } else {
        journal.acknowledge(&poll.replica, &cursor)
    };
    if !valid {
        return Err(new_api_error(
            StatusCode::BAD_REQUEST,
            "invalid_replica_cursor",
        ));
    }
    let mut changed = journal.changed.subscribe();
    if journal.cursor() == cursor {
        let _ = tokio::time::timeout(*POLL_WAIT, changed.changed()).await;
    }
    let batch = state
        .replication_batch(&cursor, poll.scope == "history")
        .ok_or_else(unavailable)?;
    let mut response = crate::response::json(StatusCode::OK, batch)?;
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

fn unavailable() -> Error {
    new_api_error(StatusCode::SERVICE_UNAVAILABLE, "replication_unavailable")
}

struct ReplicaProgress {
    cursor: Cursor,
    received_at: Option<Instant>,
    /// N1：当てた差分が欠けなく含む持ち主の時刻（マイクロ秒）。切断したら None
    as_of_micros: Option<i64>,
    full_state: bool,
    synchronous_writes: bool,
    blob_gc_nonce: Option<String>,
}

impl ReplicaProgress {
    fn seq_read_ready(&self) -> bool {
        self.full_state
            && self.synchronous_writes
            && self.received_at.is_some_and(|at| at.elapsed() < LINK_TIMEOUT)
    }
}

/// 起動時の進み（まだ何も当てていない）。待たされた時間を M0 の段階時間に出すロックで包む
fn progress_lock() -> crate::timed_lock::TimedAsyncRwLock<ReplicaProgress> {
    crate::timed_lock::TimedAsyncRwLock::new(
        ReplicaProgress {
            cursor: Cursor::default(),
            received_at: None,
            as_of_micros: None,
            full_state: false,
            synchronous_writes: false,
            blob_gc_nonce: None,
        },
        &crate::phase::REPLICA_PROGRESS_READ_WAIT,
        &crate::phase::REPLICA_PROGRESS_WRITE_WAIT,
    )
}

/// A1：このプロセスの複製（待受が複数あっても 1 つ）
static REPLICA: std::sync::OnceLock<Arc<Replica>> = std::sync::OnceLock::new();


pub(crate) struct Replica {
    http: Client<HttpConnector, Body>,
    origin: String,
    forward_origin: String,
    forward_host: HeaderValue,
    name: String,
    /// A1：この複製の地域（手元で返す利用者・手元のログインの地域。既定は名前）
    region: String,
    seq_reads: bool,
    token: HeaderValue,
    state: Arc<OwnerState>,
    // Readiness and the applied cursor move together. Requests already in progress
    // may overlap later changes, just as they do on the owner's handlers.
    // M0：待たされたときだけ replica_progress_read_wait・_write_wait に記録する（戻り値は tokio の RwLock と同じ）
    progress: crate::timed_lock::TimedAsyncRwLock<ReplicaProgress>,
    // C3: session writes; seq mode uses user IDs so a new token cannot lose the barrier.
    recent_writes: Mutex<WriteBarriers>,
    // 延長戦 15a：手元で返す画像の前に見る IP BAN の一覧（正の DB から読む）
    ip_bans: crate::ip_ban_store::IpBanList,
    ban_db: sqlx::PgPool,
    // 手元の PG18（初期データ、走行中は読むだけ）で引いた画像ごとの行。走行中の可否は毎回複製の状態で決める
    initial_rows: Mutex<HashMap<Box<str>, Arc<InitialImageRow>>>,
    // 延長戦 15（N2）：持ち主に届いた受け取り確認の位置と、送信中の本数（ACK_PIPELINE まで）
    acks: Mutex<AckBook>,
    /// EA：当てた位置が進むたびに起こす（受け口の wait_applied_cursor）
    applied: tokio::sync::Notify,
    /// 進み（位置・印の時刻）を更新したら起こす。B の印の待ちが 1ms ごとに読みロックを取り直さずに済む
    progressed: tokio::sync::Notify,
    /// follow（receive_batch）どうしの直列化。差分の適用の間 progress の書きロックを持たないための門
    apply_gate: tokio::sync::Mutex<()>,
    /// 見張り：いま当ててよい follow の世代（起こし直したら上げる。古い follow は当てる前に見て抜ける）
    follow_generation: std::sync::atomic::AtomicU64,
    /// 見張り：follow が最後に進んだ時刻（poll の結果を受けた・当てた・切断を処理した）
    follow_beat: Mutex<Instant>,
    /// N1′：印の遅れの見張りと、いま使ってよい読みの古さ D
    n1_guard: n1::LagGuard,
}


pub(crate) fn strip_hop_headers(headers: &mut HeaderMap) {
    if let Some(connection) = headers
        .get(header::CONNECTION)
        .and_then(|h| h.to_str().ok())
        .map(str::to_owned)
    {
        for name in connection.split(',').map(str::trim) {
            headers.remove(name);
        }
    }
    for name in [
        "connection",
        "keep-alive",
        "proxy-authenticate",
        "proxy-authorization",
        "te",
        "trailer",
        "transfer-encoding",
        "upgrade",
    ] {
        headers.remove(name);
    }
}

// Keep uncovered/DB-only reads on the owner. These local routes use the existing
// authorization and response handlers against the replicated Inner, with its SQL
// fallback still pointing at the authoritative DB for historical rows.
/// 欧米の直受け（frontend/edge.rs、`ISUREAL_EDGE_FRONTEND=1`）が複製の処理（`dispatch`）へ渡す GET か。
/// 全状態の複製（`ISUREAL_REPLICA_LOCAL=all`・`seq`、B）のときだけ `local_read` の GET を渡す。history（採用構成）では
/// false で、従来どおり受け口から持ち主へ直接送る（nginx の `location /api/` と同じ）。E882 は直受けがこの GET を
/// 持ち主へ直接送ったため、REPLICA_LOCAL=all でも手元の読みが 1 件も起きず B を測れていなかった
pub(crate) fn edge_local_read(method: &Method, path: &str) -> bool {
    *FULL_READS && local_read(method, path)
}

fn local_read(method: &Method, path: &str) -> bool {
    // 延長戦 14：ISUREAL_REPLICA_LOCAL=history の複製は Memories だけを地域内で返す（この process の DB は手元の
    // PostgreSQL の初期データ。マニュアルで Memories の期待値は初期データ）。認可はセッションと利用者の複製で行う
    if *FULL_READS && history_read(method, path) {
        return true;
    }
    if *HISTORY_ONLY && !*FULL_READS {
        return history_read(method, path);
    }
    *method == Method::GET
        && (matches!(
            path,
            "/api/me"
                | "/api/users"
                | "/api/posting-window/current"
                | "/api/posts/me/current"
                | "/api/feeds/friends"
                | "/api/feeds/public"
                | "/api/feeds/friends-of-friends"
                // W8：フォローは関係の差分（a_follows・b_follows）と写真で複製され、ハンドラーはメモリだけで答える。
                // E930 では欧米の following が 1 走行 2,515 件 asia1 へ中継され、受け口で 160ms（手元の読みは 53ms）
                | "/api/feeds/following"
        ) || path.starts_with("/api/users/")
            || path.starts_with("/api/posts/"))
}

fn history_read(method: &Method, path: &str) -> bool {
    *method == Method::GET
        && (path == "/api/memories"
            || path.starts_with("/api/memories/")
            || path == "/api/me/export")
}



#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use tests::test_replica;

#[cfg(test)]
mod seq_reads_tests;

#[cfg(test)]
mod regional_session_tests;

#[cfg(test)]
mod fresh_reads_tests;

#[cfg(test)]
mod forward_routes_tests;

#[cfg(test)]
mod asia_history_tests;

#[cfg(test)]
mod edge_ryw_tests;

#[cfg(test)]
mod pruned_owner_tests;

#[cfg(test)]
mod dispatch_uri_tests;

#[cfg(test)]
mod history_tests;

#[cfg(test)]
mod n1_hold_tests;
