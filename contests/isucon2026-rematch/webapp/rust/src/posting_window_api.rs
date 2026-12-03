use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use axum::Extension;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use chrono::{DateTime, Utc};
use serde::Serialize;
use tokio::time::Instant;

use crate::api_error::Error;
use crate::context::HandlerContext;
use crate::posting_window::PostingWindow;
use crate::response::json;
use crate::session::Session;
use crate::timefmt::rfc3339_nano;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CurrentPostingWindowResponse {
    pub id: String,
    pub region: String,
    pub local_date: String,
    #[serde(serialize_with = "rfc3339_nano")]
    pub starts_at: DateTime<Utc>,
    #[serde(serialize_with = "rfc3339_nano")]
    pub on_time_deadline: DateTime<Utc>,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GetCurrentPostingWindowResponse {
    pub window: Option<CurrentPostingWindowResponse>,
    pub has_posted: bool,
    pub can_post: bool,
    pub deletion_count: i64,
}

pub async fn get_current_posting_window_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
) -> Result<Response, Error> {
    #[derive(sqlx::FromRow)]
    struct PostingWindowState {
        #[sqlx(flatten)]
        posting_window: PostingWindow,
        active: i64,
        deleted: i64,
    }
    // 状態の持ち主が有効ならメモリで答える（ccarch-N6。下の SQL と同じ：利用者の地域の有効な期間と、同じ日付の自分の投稿数）
    if let Some(owner) = crate::state::owner()
        && let Some(user) = owner.user(&session.user_id)
    {
        let Some(window) = owner.active_window(&user.region) else {
            return json(StatusCode::OK, GetCurrentPostingWindowResponse::default());
        };
        if let Some((active, deleted)) = owner.day_counts(&user.id, window.local_date) {
            if active == 0 {
                throttle_post(&window.region, &window.id).await;
            }
            return json(StatusCode::OK, current_response(&window, active, deleted));
        }
    }
    crate::replica::guard_read_sql_fallback()?;
    let state: Option<PostingWindowState> = sqlx::query_as(
        r#"
   SELECT w.id, w.region, w.local_date, w.starts_at, w.on_time_deadline, w.ended_at,
          count(p.id) FILTER (WHERE p.deleted_at IS NULL) AS active,
          count(p.id) FILTER (WHERE p.deleted_at IS NOT NULL) AS deleted
   FROM users u JOIN posting_windows w ON w.region = u.region AND w.ended_at IS NULL
   LEFT JOIN posting_windows posted_window ON posted_window.local_date = w.local_date
   LEFT JOIN posts p ON p.author_id = u.id AND p.posting_window_id = posted_window.id
   WHERE u.id = $1
   GROUP BY w.id
  "#,
    )
    .bind(&session.user_id)
    .fetch_optional(&h.db)
    .await?;
    let Some(state) = state else {
        return json(StatusCode::OK, GetCurrentPostingWindowResponse::default());
    };
    if state.active == 0 {
        throttle_post(&state.posting_window.region, &state.posting_window.id).await;
    }
    json(
        StatusCode::OK,
        current_response(&state.posting_window, state.active, state.deleted),
    )
}

fn current_response(
    window: &PostingWindow,
    active: i64,
    deleted: i64,
) -> GetCurrentPostingWindowResponse {
    GetCurrentPostingWindowResponse {
        window: Some(CurrentPostingWindowResponse {
            id: window.id.clone(),
            region: window.region.clone(),
            local_date: window.local_date.format("%Y-%m-%d").to_string(),
            starts_at: window.starts_at,
            on_time_deadline: window.on_time_deadline,
        }),
        has_posted: active > 0,
        can_post: active == 0 && deleted < 2 && Utc::now() >= window.starts_at,
        deletion_count: deleted,
    }
}

/// M2（利用者の marie673 分析 11〜13番、E121）：投稿直前の GET /api/posting-window/current を地域ごとの間隔で待たせ、
/// 最終日の一斉投稿を均す。未投稿（active==0）の利用者だけが対象で、応答の内容は変えない。
/// ISUREAL_POST_RATE_ASIA / _EUROPE / _AMERICA（件/秒、未設定・0＝無効）。期間（window.id）が変わったら待ち行列を捨てる。
struct PostGate {
    window: String,
    next: Instant,
    // E532：この期間を門が初めて見た時刻（初動の割合を使う範囲の起点）
    opened: Instant,
}

static POST_GATES: LazyLock<HashMap<&'static str, (Duration, Mutex<PostGate>)>> =
    LazyLock::new(|| {
        let mut gates = HashMap::new();
        for (region, key) in [
            ("asia", "ISUREAL_POST_RATE_ASIA"),
            ("europe", "ISUREAL_POST_RATE_EUROPE"),
            ("america", "ISUREAL_POST_RATE_AMERICA"),
        ] {
            let rate: f64 = std::env::var(key)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(0.0);
            if rate > 0.0 {
                gates.insert(
                    region,
                    (
                        Duration::from_secs_f64(1.0 / rate),
                        Mutex::new(PostGate {
                            window: String::new(),
                            next: Instant::now(),
                            opened: Instant::now(),
                        }),
                    ),
                );
            }
        }
        gates
    });

/// E122：既定では最終日（3地域の期間の開始が 1.5 秒以内＝通知の stagger と同じ判定）だけ待たせる。E121 #51158 では通常日にも
/// 掛かって4日目の Q が落ちた（5日目 asia 1,100→525）。ISUREAL_POST_RATE_FINAL_ONLY=0 で毎日。
pub(crate) fn final_day_now() -> bool {
    let Some(state) = crate::state::owner() else {
        return false;
    };
    let (Some(asia), Some(europe), Some(america)) = (
        state.active_window("asia"),
        state.active_window("europe"),
        state.active_window("america"),
    ) else {
        return false;
    };
    let starts = [asia.starts_at, europe.starts_at, america.starts_at];
    let earliest = starts.iter().min().copied().unwrap_or(asia.starts_at);
    let latest = starts.iter().max().copied().unwrap_or(asia.starts_at);
    (latest - earliest).num_milliseconds() <= 1500
}

static POST_RATE_FINAL_ONLY: LazyLock<bool> =
    LazyLock::new(|| std::env::var("ISUREAL_POST_RATE_FINAL_ONLY").as_deref() != Ok("0"));

/// E532（E528 の最終日：最初の約 5 秒は投稿 19〜52ms で終わるのに門の待ちが 0.25→1.08 秒。E516 の上限なしの門は GP が
/// 下がった）：期間を門が初めて見てから `ISUREAL_POST_RATE_EARLY_MS` の間に割り当てる枠だけ、地域ごとの
/// `ISUREAL_POST_RATE_EARLY_ASIA` / `_EUROPE` / `_AMERICA`（件/秒）の間隔にする。その後は通常の割合。未設定なら従来どおり
static EARLY_WINDOW: LazyLock<Duration> = LazyLock::new(|| {
    Duration::from_millis(
        std::env::var("ISUREAL_POST_RATE_EARLY_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0),
    )
});

static EARLY_INTERVALS: LazyLock<HashMap<&'static str, Duration>> = LazyLock::new(|| {
    [
        ("asia", "ISUREAL_POST_RATE_EARLY_ASIA"),
        ("europe", "ISUREAL_POST_RATE_EARLY_EUROPE"),
        ("america", "ISUREAL_POST_RATE_EARLY_AMERICA"),
    ]
    .into_iter()
    .filter_map(|(region, key)| {
        let rate: f64 = std::env::var(key).ok()?.parse().ok()?;
        (rate > 0.0).then(|| (region, Duration::from_secs_f64(1.0 / rate)))
    })
    .collect()
});

/// E847（E846 の最終日：asia の投稿の開始が 4〜7 秒後に毎秒 200〜237 件で一定＝この門の 240 件/秒が律速。欧米が終わった後の
/// asia の上りは 84〜91MB/s で、上りの総量は 3 秒目に 約 143MB/s まで出ていた。完了が 9〜10 秒後の 309 件は GP に間に合わない）：
/// 最終日（final_day_now）だけ、地域ごとの `ISUREAL_POST_RATE_FINAL_ASIA` / `_EUROPE` / `_AMERICA`（件/秒）の間隔にする。
/// 未設定なら従来どおり。欧米へ譲る待ち（EDGE_YIELD）はこの後に従来どおり掛かる
static FINAL_INTERVALS: LazyLock<HashMap<&'static str, Duration>> = LazyLock::new(|| {
    [
        ("asia", "ISUREAL_POST_RATE_FINAL_ASIA"),
        ("europe", "ISUREAL_POST_RATE_FINAL_EUROPE"),
        ("america", "ISUREAL_POST_RATE_FINAL_AMERICA"),
    ]
    .into_iter()
    .filter_map(|(region, key)| {
        let rate: f64 = std::env::var(key).ok()?.parse().ok()?;
        (rate > 0.0).then(|| (region, Duration::from_secs_f64(1.0 / rate)))
    })
    .collect()
});

fn final_interval(region: &str) -> Option<Duration> {
    let interval = FINAL_INTERVALS.get(region).copied()?;
    final_day_now().then_some(interval)
}

fn early_interval(region: &str, slot: Instant, opened: Instant) -> Option<Duration> {
    early_interval_with(
        *EARLY_WINDOW,
        EARLY_INTERVALS.get(region).copied(),
        slot,
        opened,
    )
}

fn early_interval_with(
    window: Duration,
    early: Option<Duration>,
    slot: Instant,
    opened: Instant,
) -> Option<Duration> {
    early.filter(|_| slot < opened + window)
}

async fn throttle_post(region: &str, window_id: &str) {
    let Some((interval, gate)) = POST_GATES.get(region) else {
        return;
    };
    if *POST_RATE_FINAL_ONLY && !final_day_now() {
        return;
    }
    let started = std::time::Instant::now();
    // 鍵の外で決める（final_day_now は持ち主の状態を読む）
    let interval = final_interval(region).unwrap_or(*interval);
    let slot = {
        let mut gate = gate.lock().unwrap();
        let now = Instant::now();
        if gate.window != window_id {
            gate.window = window_id.to_owned();
            gate.next = now;
            gate.opened = now;
        }
        let slot = if gate.next > now { gate.next } else { now };
        gate.next = slot + early_interval(region, slot, gate.opened).unwrap_or(interval);
        slot
    };
    wait_for_slot_or_room(slot, gate_inflight(region)).await;
    if region == "asia" {
        yield_to_edge_posts().await;
    } else {
        expect_edge_post();
    }
    crate::phase::POST_GATE.since(started);
}

/// E536（E532 の最終日：asia の投稿の山が asia2 を埋め、欧米の投稿が 6〜8 秒で GP の判定に遅れた。欧米は 1.5 倍）：
/// 処理中の欧米の投稿が `ISUREAL_POST_GATE_EDGE_YIELD`（既定 0＝無効）本以上の間、asia の門は割り当ての時刻の後も
/// 最大 `EDGE_YIELD_MAX` 待つ（欧米の投稿が終わるたびに確かめる）
static EDGE_YIELD: LazyLock<usize> = LazyLock::new(|| {
    std::env::var("ISUREAL_POST_GATE_EDGE_YIELD")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
});
/// E541：譲る待ちの上限を `ISUREAL_POST_GATE_EDGE_YIELD_MAX_MS`（既定 1000ms）で変えられるようにする
static EDGE_YIELD_MAX: LazyLock<Duration> = LazyLock::new(|| {
    Duration::from_millis(
        std::env::var("ISUREAL_POST_GATE_EDGE_YIELD_MAX_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1000),
    )
});
static EDGE_POSTS_IN_FLIGHT: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);
static EDGE_POST_DONE: tokio::sync::Notify = tokio::sync::Notify::const_new();

fn edge_has_room(limit: usize) -> bool {
    EDGE_POSTS_IN_FLIGHT.load(std::sync::atomic::Ordering::Relaxed)
        + EDGE_POSTS_EXPECTED.load(std::sync::atomic::Ordering::Relaxed)
        < limit
}

/// E543（E537 の内訳：欧米の投稿は受け口から asia1 に届くまで約 3 秒かかり、その間は譲る判定に数えられなかった）：
/// 欧米の利用者が門（posting-window）を通ったら「まもなく届く投稿」として `ISUREAL_POST_GATE_EDGE_EXPECT_MS`
/// （既定 0＝数えない）の間、または投稿が asia1 に届くまで数える
static EDGE_EXPECT: LazyLock<Duration> = LazyLock::new(|| {
    Duration::from_millis(
        std::env::var("ISUREAL_POST_GATE_EDGE_EXPECT_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0),
    )
});
static EDGE_POSTS_EXPECTED: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn saturating_decrement(counter: &std::sync::atomic::AtomicUsize) {
    let _ = counter.try_update(
        std::sync::atomic::Ordering::Relaxed,
        std::sync::atomic::Ordering::Relaxed,
        |value| value.checked_sub(1),
    );
}

fn expect_edge_post() {
    let ttl = *EDGE_EXPECT;
    if ttl.is_zero() || *EDGE_YIELD == 0 {
        return;
    }
    EDGE_POSTS_EXPECTED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    tokio::spawn(async move {
        tokio::time::sleep(ttl).await;
        saturating_decrement(&EDGE_POSTS_EXPECTED);
        EDGE_POST_DONE.notify_one();
    });
}

/// E546（E542：譲る待ちで asia の投稿の山がならされ asia の GP 318→811）：処理中の投稿全体が
/// `ISUREAL_POST_GATE_ASIA_MAX_INFLIGHT`（既定 0＝無効）本以上の間も、asia の門は同じ上限まで待つ
static ASIA_MAX_INFLIGHT: LazyLock<usize> = LazyLock::new(|| {
    std::env::var("ISUREAL_POST_GATE_ASIA_MAX_INFLIGHT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
});

fn asia_has_room(cap: usize) -> bool {
    cap == 0 || POSTS_IN_FLIGHT.load(std::sync::atomic::Ordering::Relaxed) < cap
}

async fn yield_to_edge_posts() {
    let limit = *EDGE_YIELD;
    let cap = *ASIA_MAX_INFLIGHT;
    if limit == 0 && cap == 0 {
        return;
    }
    let deadline = tokio::time::sleep(*EDGE_YIELD_MAX);
    tokio::pin!(deadline);
    loop {
        let edge_done = EDGE_POST_DONE.notified();
        tokio::pin!(edge_done);
        edge_done.as_mut().enable();
        let any_done = POST_DONE.notified();
        tokio::pin!(any_done);
        any_done.as_mut().enable();
        if (limit == 0 || edge_has_room(limit)) && asia_has_room(cap) {
            return;
        }
        tokio::select! {
            _ = &mut deadline => return,
            _ = &mut edge_done => {}
            _ = &mut any_done => {}
        }
    }
}

/// E516（E511 の最終日：門の待ち post_gate 1.9〜2.7 秒、投稿そのものは 0.5〜2 秒）：門を仕事のあるときだけ待たせる。
/// `ISUREAL_POST_GATE_INFLIGHT`（既定 0＝従来どおり割り当ての時刻まで待つ）が正なら、処理中の投稿（`PostInFlight`）が
/// その本数より少ない間は割り当ての時刻を待たずに通す。投稿が終わるたびに待っている 1 人を起こす
static GATE_INFLIGHT: LazyLock<usize> = LazyLock::new(|| {
    std::env::var("ISUREAL_POST_GATE_INFLIGHT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
});
static POSTS_IN_FLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static POST_DONE: tokio::sync::Notify = tokio::sync::Notify::const_new();

/// E544：欧米の門だけに効かせる `ISUREAL_POST_GATE_INFLIGHT_EDGE`（既定 0＝無効）。asia の門は従来どおり `GATE_INFLIGHT`
/// （E516 で asia に効かせると GP が下がった。欧米は件数が少なく、asia の門が欧米に譲る E539〜E543 と組む）
static GATE_INFLIGHT_EDGE: LazyLock<usize> = LazyLock::new(|| {
    std::env::var("ISUREAL_POST_GATE_INFLIGHT_EDGE")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
});

fn gate_inflight(region: &str) -> usize {
    if region == "asia" {
        *GATE_INFLIGHT
    } else {
        *GATE_INFLIGHT_EDGE
    }
}

fn room_for_post(limit: usize) -> bool {
    POSTS_IN_FLIGHT.load(std::sync::atomic::Ordering::Relaxed) < limit
}

async fn wait_for_slot_or_room(slot: Instant, limit: usize) {
    if limit == 0 {
        tokio::time::sleep_until(slot).await;
        return;
    }
    let sleep = tokio::time::sleep_until(slot);
    tokio::pin!(sleep);
    loop {
        let done = POST_DONE.notified();
        tokio::pin!(done);
        // 先に登録してから空きを見る（見た後の完了の通知を取りこぼさない）
        done.as_mut().enable();
        if room_for_post(limit) {
            return;
        }
        tokio::select! {
            _ = &mut sleep => return,
            _ = &mut done => {}
        }
    }
}

/// 投稿の処理中を数える（作成の API の間だけ持つ）。落とすと待っている 1 人を起こす
/// E536：欧米の待受の投稿は別にも数える（asia の門が道を譲る判定）
pub(crate) struct PostInFlight {
    edge: bool,
}

impl PostInFlight {
    pub(crate) fn start(region: &str) -> Self {
        POSTS_IN_FLIGHT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let edge = region != "asia";
        if edge {
            EDGE_POSTS_IN_FLIGHT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // E543：届いた投稿は「まもなく届く」から外す
            saturating_decrement(&EDGE_POSTS_EXPECTED);
        }
        Self { edge }
    }
}

impl Drop for PostInFlight {
    fn drop(&mut self) {
        POSTS_IN_FLIGHT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        if *GATE_INFLIGHT > 0 || *GATE_INFLIGHT_EDGE > 0 || *ASIA_MAX_INFLIGHT > 0 {
            POST_DONE.notify_one();
        }
        if self.edge {
            EDGE_POSTS_IN_FLIGHT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
            if *EDGE_YIELD > 0 {
                EDGE_POST_DONE.notify_one();
            }
        }
    }
}

#[cfg(test)]
mod tests;
