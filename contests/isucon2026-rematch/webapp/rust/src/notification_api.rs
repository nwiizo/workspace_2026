use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::Response;
use chrono::{DateTime, Utc};
use futures_util::StreamExt;
use tokio::time::{Instant, MissedTickBehavior, interval_at};

use crate::api_error::Error;
use crate::context::HandlerContext;
use crate::logger;
pub use crate::notification::GetNotificationsResponse;
use crate::session::Session;

pub async fn get_notifications_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
) -> Result<Response, Error> {
    let user_id = session.user_id.clone();
    let memory_only = *NOTIFY_MEMORY_ONLY && crate::state::owner().is_some();
    let connected_at: DateTime<Utc> = if memory_only {
        db_clock_now(&h.db).await?
    } else {
        sqlx::query_scalar("SELECT clock_timestamp()")
            .fetch_one(&h.db)
            .await?
    };
    let mut window_version = h.window_version.clone();
    let event = async move {
        let period = Duration::from_millis(500);
        let mut ticker = interval_at(Instant::now() + period, period);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        window_version.mark_unchanged();
        // 状態の持ち主が有効なら、通知の検索は接続直後・期間の変化時・10回に1回だけ（ccarch-N6）。
        // 通知の行は期間の開始と同じトランザクションで作られ、開始はこのプロセスが期間の版を進めるので結果は同じ。
        let mut ticks_since_query = 0u32;
        let mut window_changed = true;
        loop {
            let user = match crate::state::sync::get_user_fast(&h.db, &user_id).await {
                Ok(user) => user,
                Err(err) => {
                    if !err.is_no_rows() {
                        logger::error("failed to get notification recipient", &err);
                    }
                    return None;
                }
            };
            if user.region != session.region {
                return None;
            }
            let owner = crate::state::owner();
            // P1（maintainer 14:15 の依頼 2）：memory_only では毎回メモリで答え、SQL は「有効な期間が有るのにメモリに
            // その期間の通知の表が無い」とき（再起動の直後など）の 10 回に1回だけにする
            let memory_window = memory_only
                && owner.is_some_and(|state| state.active_window(&session.region).is_some());
            let query_now = if memory_only && owner.is_some() {
                memory_window && ticks_since_query >= 10
            } else {
                window_changed || ticks_since_query >= 10 || owner.is_none()
            };
            // 期間の変化で起きたときは、開始が入れたメモリの通知で答える（段階2g）。安全のための定期確認は SQL のまま
            let from_memory = if memory_only || (window_changed && ticks_since_query < 10) {
                crate::state::owner().and_then(|state| {
                    state.notification_for(&user_id, &session.region, connected_at)
                })
            } else {
                None
            };
            window_changed = false;
            ticks_since_query += 1;
            let notification: Result<Option<GetNotificationsResponse>, sqlx::Error> =
                if let Some(found) = from_memory {
                    Ok(found)
                } else if !query_now {
                    Ok(None)
                } else {
                    ticks_since_query = 0;
                    sqlx::query_as(
                        r#"
    SELECT n.id, n.posting_window_id, w.region, n.created_at
    FROM notifications n JOIN posting_windows w ON w.id = n.posting_window_id
    WHERE n.user_id = $1 AND n.created_at > $2 AND w.ended_at IS NULL
    ORDER BY n.created_at, n.id LIMIT 1
   "#,
                    )
                    .bind(&user_id)
                    .bind(connected_at)
                    .fetch_optional(&h.db)
                    .await
                };
            match notification {
                Ok(Some(notification)) => {
                    // 三地域が近接して開始したときだけ配信時刻を分散する。待機中に期間が終了・更新されたら、
                    // 古い通知を配らず通常の検索に戻る。通知行の作成時刻と対象は変更しない。
                    while let Some(wait) = notification_stagger(&notification) {
                        tokio::select! {
                            _ = tokio::time::sleep(wait) => {}
                            changed = window_version.changed() => {
                                if changed.is_err() {
                                    return None;
                                }
                                window_changed = true;
                                break;
                            }
                        }
                        let Ok(user) = crate::state::sync::get_user_fast(&h.db, &user_id).await else {
                            return None;
                        };
                        if user.region != session.region {
                            return None;
                        }
                        // 初期化で持ち主が無効になった場合も、終了した期間の通知を送らない。
                        let current = match crate::state::owner() {
                            Some(state) => state
                                .active_window(&session.region)
                                .is_some_and(|window| window.id == notification.posting_window_id),
                            None => sqlx::query_scalar::<_, bool>(
                                "SELECT EXISTS(SELECT 1 FROM posting_windows WHERE id = $1 AND ended_at IS NULL)",
                            )
                            .bind(&notification.posting_window_id)
                            .fetch_one(&h.db)
                            .await
                            .unwrap_or(false),
                        };
                        if !current {
                            window_changed = true;
                            break;
                        }
                    }
                    if window_changed {
                        continue;
                    }
                    let data = match serde_json::to_string(&notification) {
                        Ok(data) => data,
                        Err(err) => {
                            logger::error("failed to encode notification", &err);
                            return None;
                        }
                    };
                    return Some(Ok::<_, Infallible>(format!("data: {data}\n\n")));
                }
                Ok(None) => {}
                Err(err) => {
                    logger::error("failed to get notification", &err);
                    return None;
                }
            }
            // 500ms ごとの確認に加え、投稿期間の開始・終了を検知したら直ちに確認する
            tokio::select! {
                _ = ticker.tick() => {}
                changed = window_version.changed() => {
                    window_changed = true;
                    if changed.is_err() {
                        ticker.tick().await;
                    }
                }
            }
        }
    };
    let stream = futures_util::stream::once(event).filter_map(|event| async move { event });
    Ok(Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from_stream(stream))
        .map_err(anyhow::Error::from)?)
}

/// P1（maintainer 14:15 の依頼 2）：`ISUREAL_NOTIFY_MEMORY_ONLY=1`（既定 0＝従来）。持ち主が有るプロセスは、通知の SSE を
/// 持ち主のメモリ（期間の開始と同じトランザクションで作った通知の表）だけで答え、接続ごとの `SELECT clock_timestamp()` と
/// 10 回に1回の安全確認の SQL をやめる。撤回は 0 にして deploy unit。
static NOTIFY_MEMORY_ONLY: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
    std::env::var("ISUREAL_NOTIFY_MEMORY_ONLY").is_ok_and(|v| v == "1")
});

/// 期間の starts_at（＝通知の created_at）は DB の `clock_timestamp()` なので、接続時刻も DB の時計に揃える。
/// DB の時計と手元の時計の差を 30 秒ごとに1回だけ測り（往復の中点で）、その間は手元の時計に差を足して使う。
const DB_CLOCK_REFRESH: Duration = Duration::from_secs(30);
static DB_CLOCK_OFFSET: std::sync::Mutex<Option<(std::time::Instant, chrono::TimeDelta)>> =
    std::sync::Mutex::new(None);

async fn db_clock_now(db: &sqlx::PgPool) -> Result<DateTime<Utc>, sqlx::Error> {
    let cached = *DB_CLOCK_OFFSET.lock().unwrap();
    if let Some((at, offset)) = cached
        && at.elapsed() < DB_CLOCK_REFRESH
    {
        return Ok(Utc::now() + offset);
    }
    let before = Utc::now();
    let db_now: DateTime<Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(db)
        .await?;
    let after = Utc::now();
    let midpoint = before + (after - before) / 2;
    let offset = db_now - midpoint;
    *DB_CLOCK_OFFSET.lock().unwrap() = Some((std::time::Instant::now(), offset));
    Ok(after + offset)
}

/// 持ち主の無いプロセス（asia2・欧米の予備）だけがこの監視を使う。持ち主は開始のコミットで直接起こす（server.rs）。
/// これらは通常 SSE を受けないので、飽和した asia2 の PG へ毎秒20回×プロセス数を投げない（architect-cc 12）。
/// `ISUREAL_WINDOW_WATCH_MS`（既定1000、旧値50）。
static WINDOW_WATCH_INTERVAL: std::sync::LazyLock<Duration> = std::sync::LazyLock::new(|| {
    Duration::from_millis(
        std::env::var("ISUREAL_WINDOW_WATCH_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .filter(|ms| *ms > 0)
            .unwrap_or(1000),
    )
});

/// 有効な投稿期間（ended_at IS NULL）の集合をプロセスごとに1本の問い合わせで監視する。
/// 通知は投稿期間の作成と同じトランザクションで作られるため、集合が変われば待機中の接続が確認すればよい。
pub fn spawn_window_watcher(db: sqlx::PgPool) -> tokio::sync::watch::Receiver<u64> {
    let (tx, rx) = tokio::sync::watch::channel(0u64);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(*WINDOW_WATCH_INTERVAL);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut last: Option<Vec<String>> = None;
        loop {
            ticker.tick().await;
            let ids: Result<Vec<String>, sqlx::Error> = sqlx::query_scalar(
                "SELECT id FROM posting_windows WHERE ended_at IS NULL ORDER BY id",
            )
            .fetch_all(&db)
            .await;
            let Ok(ids) = ids else {
                continue;
            };
            if last.as_ref() != Some(&ids) {
                last = Some(ids);
                tx.send_modify(|version| *version += 1);
            }
        }
    });
    rx
}

/// luvtechno の参加記を参考に、同時期の投稿集中を分散する（独自実装）。
/// `ISUREAL_FINAL_STAGGER_MS`（既定0、無効）× 地域順だけ開始から遅らせる。
fn notification_stagger(notification: &GetNotificationsResponse) -> Option<Duration> {
    static STEP_MS: std::sync::LazyLock<i64> = std::sync::LazyLock::new(|| {
        std::env::var("ISUREAL_FINAL_STAGGER_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0)
    });
    if *STEP_MS <= 0 {
        return None;
    }
    let state = crate::state::owner()?;
    let mine = state.active_window(&notification.region)?;
    if mine.id != notification.posting_window_id {
        return None;
    }
    let starts = [
        state.active_window("asia")?.starts_at,
        state.active_window("europe")?.starts_at,
        state.active_window("america")?.starts_at,
    ];
    stagger_wait(&notification.region, *STEP_MS, starts, Utc::now())
}

fn stagger_wait(
    region: &str,
    step_ms: i64,
    starts: [DateTime<Utc>; 3],
    now: DateTime<Utc>,
) -> Option<Duration> {
    // A leading commit still sees the peers' previous windows. Give them a
    // bounded chance to commit after a quiet interval; ordinary staggered
    // openings keep their immediate delivery. Zero restores the old behavior.
    static GRACE_MS: std::sync::LazyLock<i64> = std::sync::LazyLock::new(|| {
        std::env::var("ISUREAL_FINAL_STAGGER_GRACE_MS")
            .ok()
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(300)
            .clamp(0, 1500)
    });
    let order = match region {
        // S1（investigator 00:5x）：asia も ISUREAL_FINAL_STAGGER_ASIA_MS で遅らせられる（既定は 0×step＝遅らせない）
        "asia" => 0,
        "europe" => 1,
        "america" => 2,
        _ => return None,
    };
    if step_ms <= 0 {
        return None;
    }
    let delay_ms = region_stagger_ms(region, step_ms, order)?;
    stagger_wait_for_starts(order, delay_ms, *GRACE_MS, starts, now)
}

fn stagger_wait_for_starts(
    order: usize,
    delay_ms: i64,
    grace_ms: i64,
    starts: [DateTime<Utc>; 3],
    now: DateTime<Utc>,
) -> Option<Duration> {
    if delay_ms <= 0 {
        return None;
    }
    let earliest = *starts.iter().min()?;
    let latest = *starts.iter().max()?;
    // E860（asia が最終日に最初に開いた 4 走行 E848・E849・E854・E859 は欧米の GP が 73〜89%、後か同時に開いた走行は
    // 95〜99%）：3 地域がそろったら、遅れは自分の開始ではなく最後に開いた地域の開始から数える。開く順によらず、
    // 遅らせない地域（欧米）に同じ先行の時間を渡す。最後に開いた地域が自分なら従来と同じ
    let (anchor, delay_ms) = if (latest - earliest).num_milliseconds() <= 1500 {
        (latest, delay_ms)
    } else {
        // Peers may commit one at a time: retain the grace while some are
        // close to this opening and the others are still at least 4.5s old.
        // An ordinary 3s-separated opening does not match this condition.
        let mine = starts[order];
        let pending_peers = starts.iter().all(|start| {
            let behind_ms = (mine - *start).num_milliseconds();
            (-1500..=1500).contains(&behind_ms) || behind_ms >= 4500
        });
        if grace_ms <= 0 || !pending_peers {
            return None;
        }
        (mine, delay_ms.min(grace_ms))
    };
    let delay = chrono::TimeDelta::try_milliseconds(delay_ms)?;
    let target = anchor.checked_add_signed(delay)?;
    (target - now).to_std().ok().filter(|wait| !wait.is_zero())
}

/// 延長戦（E130 #51343：america の最終日 GP 6）：地域ごとの遅れを env で上書きできるようにする。既定は従来どおり step×順
/// （europe 1 倍、america 2 倍）。`ISUREAL_FINAL_STAGGER_EUROPE_MS`／`ISUREAL_FINAL_STAGGER_AMERICA_MS`（ms、0 以下は遅らせない）
fn region_stagger_ms(region: &str, step_ms: i64, order: usize) -> Option<i64> {
    static EUROPE: std::sync::LazyLock<Option<i64>> = std::sync::LazyLock::new(|| {
        std::env::var("ISUREAL_FINAL_STAGGER_EUROPE_MS")
            .ok()?
            .parse()
            .ok()
    });
    static AMERICA: std::sync::LazyLock<Option<i64>> = std::sync::LazyLock::new(|| {
        std::env::var("ISUREAL_FINAL_STAGGER_AMERICA_MS")
            .ok()?
            .parse()
            .ok()
    });
    // S1：最終日の asia の通知だけ遅らせ、asia1 の投稿の山を欧米の後ろへずらす（既定は無効）
    static ASIA: std::sync::LazyLock<Option<i64>> = std::sync::LazyLock::new(|| {
        std::env::var("ISUREAL_FINAL_STAGGER_ASIA_MS")
            .ok()?
            .parse()
            .ok()
    });
    let configured = match region {
        "europe" => *EUROPE,
        "america" => *AMERICA,
        "asia" => *ASIA,
        _ => None,
    };
    match configured {
        Some(ms) if ms <= 0 => None,
        Some(ms) => Some(ms),
        None => step_ms.checked_mul(order as i64),
    }
}

#[cfg(test)]
mod tests;
