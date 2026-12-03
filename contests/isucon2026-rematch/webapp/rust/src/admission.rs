//! 入場制御：プロフィール画像の本文の予算、最終日の asia の投稿の本文の枠、asia の履歴系（Memories・export）の
//! 同時実行・流量・固定遅延。応答・認可・整合は変えない（待つだけ）。

use std::sync::{LazyLock, Mutex};
use std::time::Duration;

use tokio::sync::{Semaphore, SemaphorePermit};

// SOIを通過したprofile本文は集約するため、32MiB×同時要求数が無制限に残り得る。
// 投稿の並行性は保ち、profile PUTは受信前から完了まで「最大本文8本分」の予算で絞る。
// 件数の8本では、数百KiBの正規画像も32MiB枠を1本ずつ占めて待ち行列になった
// （#50931以降 204平均4.8〜14.6秒・timeout20件、8本導入前は0.7〜1.4秒・0件）。
// 宣言Content-Lengthに比例した重みを取り、最大本文の同時8本（256MiB）という上限は保つ。
// 長さ不明（chunked等）や不正な宣言は最大の重みとし、従来の8本と同じ扱いにする。
const PROFILE_UNIT: u64 = 64 * 1024;
// nginxの client_max_body_size 32m と同じ。超える宣言はnginxが413にするため、ここでは上限で丸める。
const PROFILE_MAX_BODY: u64 = 32 * 1024 * 1024;
// 要求ごとの固定費として256KiBを予約する。本文の集約コピーや画像検証を含む
// RSSの上限を保証する値ではないため、実走のRSSとOOMを別途確認する。
const PROFILE_OVERHEAD_UNITS: u32 = 4;
const PROFILE_MAX_UNITS: u32 = (PROFILE_MAX_BODY / PROFILE_UNIT) as u32 + PROFILE_OVERHEAD_UNITS;
const PROFILE_BUDGET: u32 = 8 * PROFILE_MAX_UNITS;
static PROFILE_UPLOADS: LazyLock<Semaphore> =
    LazyLock::new(|| Semaphore::new(PROFILE_BUDGET as usize));

/// 本文が宣言長を超えないのはHTTP/1のframing（hyperがContent-Lengthで打ち切る）による。
/// Transfer-Encodingが付く場合はContent-Lengthを信用せず最大の重みにする。
fn profile_weight(headers: &axum::http::HeaderMap) -> u32 {
    use axum::http::header::{CONTENT_LENGTH, TRANSFER_ENCODING};
    if headers.contains_key(TRANSFER_ENCODING) {
        return PROFILE_MAX_UNITS;
    }
    let mut lengths = headers.get_all(CONTENT_LENGTH).iter();
    let declared = match (lengths.next(), lengths.next()) {
        (Some(value), None) => value.to_str().ok().and_then(|v| v.parse::<u64>().ok()),
        _ => None,
    };
    match declared {
        Some(len) if len <= PROFILE_MAX_BODY => {
            len.div_ceil(PROFILE_UNIT) as u32 + PROFILE_OVERHEAD_UNITS
        }
        _ => PROFILE_MAX_UNITS,
    }
}

pub async fn profile_image(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let _permit = PROFILE_UPLOADS
        .acquire_many(profile_weight(request.headers()))
        .await
        .expect("private profile semaphore is never closed");
    next.run(request).await
}

/// E855（E846 の最終日：asia の投稿の本文 1,062 件のうち 309 件が 9〜10 秒後に完了して GP に間に合わない。数百本を同時に
/// 受けて上りを等分するので、全部が少しずつ進み終わりにまとまって完了する）：最終日（final_day_now）だけ、asia の待受で
/// 同時に読む投稿の本文を `ISUREAL_FINAL_UPLOAD_SLOTS_ASIA` 本（既定 0＝無効）にする。読まない接続は TCP の受信窓が埋まって
/// 送り手が止まり、帯域は読んでいる接続へ回る＝先着順に近い順で早く完了する。枠は本文を読み終えた（または捨てた）時に返す。
/// 宣言 64KiB 以下（欧米の受け口からの本文なしの投稿）は対象外。応答・認可・整合は変えない（読む順だけ）
static FINAL_UPLOAD_SLOTS: LazyLock<Option<std::sync::Arc<Semaphore>>> = LazyLock::new(|| {
    let slots = std::env::var("ISUREAL_FINAL_UPLOAD_SLOTS_ASIA")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    (slots > 0).then(|| std::sync::Arc::new(Semaphore::new(slots)))
});
const FINAL_UPLOAD_MIN_BYTES: u64 = 64 * 1024;

fn declared_body_len(headers: &axum::http::HeaderMap) -> Option<u64> {
    headers
        .get(axum::http::header::CONTENT_LENGTH)?
        .to_str()
        .ok()?
        .parse()
        .ok()
}

pub async fn asia_final_upload_slot(
    axum::extract::State(h): axum::extract::State<std::sync::Arc<crate::context::HandlerContext>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let Some(slots) = FINAL_UPLOAD_SLOTS.as_ref() else {
        return next.run(request).await;
    };
    if h.config.region != "asia"
        || !declared_body_len(request.headers()).is_some_and(|len| len > FINAL_UPLOAD_MIN_BYTES)
        || !crate::posting_window_api::final_day_now()
    {
        return next.run(request).await;
    }
    let started = std::time::Instant::now();
    let Ok(permit) = std::sync::Arc::clone(slots).acquire_owned().await else {
        return next.run(request).await;
    };
    crate::phase::FINAL_UPLOAD_SLOT.since(started);
    let (parts, body) = request.into_parts();
    let body = axum::body::Body::from_stream(PermitStream {
        inner: body.into_data_stream(),
        permit: Some(permit),
    });
    next.run(axum::extract::Request::from_parts(parts, body)).await
}

/// 本文を読み終える（終端・誤り）か捨てられるまで枠を持つ
struct PermitStream {
    inner: axum::body::BodyDataStream,
    permit: Option<tokio::sync::OwnedSemaphorePermit>,
}

impl futures_util::Stream for PermitStream {
    type Item = Result<bytes::Bytes, axum::Error>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        let item = std::task::ready!(std::pin::Pin::new(&mut self.inner).poll_next(cx));
        if !matches!(item, Some(Ok(_))) {
            self.permit = None;
        }
        std::task::Poll::Ready(item)
    }
}

// M1（architect-cc、marie673 63万点の「asia1の履歴系リクエストの同時実行数を制限」513k→546k）。
// Memoriesはclosed-loopの履歴利用者だけが呼び、翌日の人数（投稿→友達フィードの鎖）には入らない。
// 同時実行を絞ってCPUとDB接続を投稿の鎖へ回す。`ISUREAL_HISTORY_LIMIT`（既定0＝無制限）。応答・認可は変えない（待つだけ）。
static HISTORY: LazyLock<Option<Semaphore>> = LazyLock::new(|| {
    let limit = std::env::var("ISUREAL_HISTORY_LIMIT")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .unwrap_or(0);
    (limit > 0).then(|| Semaphore::new(limit))
});

/// 延長戦 13：絞りは asia の履歴だけに掛ける（地域ごとに分ける）。従来は 1 プロセスの全地域で 1 つの枠と流量を
/// 共有していたので、倍率 1.5 の欧米の Memories が asia の行列の後ろで待ち、asia の流量の枠も分け合っていた
/// （E402 の欧米の Memories 0.46〜0.62 秒、地域間の往復は約 0.1 秒）。上位陣と同じく、空いた処理能力を欧米へ回す。
/// 欧米は枠・流量・固定遅延を掛けない。
fn throttled(region: &str) -> bool {
    region == "asia"
}

/// 履歴の読み取り（Memories）の枠を取る（無制限なら None）
pub async fn history(region: &str) -> Option<SemaphorePermit<'static>> {
    match HISTORY.as_ref().filter(|_| throttled(region)) {
        Some(permits) => permits.acquire().await.ok(),
        None => None,
    }
}

/// X1（延長戦、luvtechno 7・8・marie673 11〜13）：asia の履歴系（Memories）の応答を意図的に遅らせ、空いた処理能力を
/// 倍率 1.5 の欧米へ回す。asia の Memories は asia2 のプロセスが受けるので、その unit にだけ置く。
/// `ISUREAL_HISTORY_RATE`（要求/秒の上限、0＝無効。marie673 は 500）と `ISUREAL_HISTORY_DELAY_MS`（固定の遅延、0＝無効。
/// luvtechno は 150〜300）。応答・認可は変えない（待つだけ）。
static HISTORY_RATE: LazyLock<Option<(Duration, Mutex<tokio::time::Instant>)>> = LazyLock::new(|| {
    let rate: f64 = std::env::var("ISUREAL_HISTORY_RATE")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0.0);
    (rate > 0.0).then(|| {
        (
            Duration::from_secs_f64(1.0 / rate),
            Mutex::new(tokio::time::Instant::now()),
        )
    })
});

static HISTORY_DELAY: LazyLock<Duration> = LazyLock::new(|| {
    Duration::from_millis(
        std::env::var("ISUREAL_HISTORY_DELAY_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0),
    )
});

/// E841（E840：asia の投稿の上限を外すと 5 日目 1,374 人になるが、asia1 は 4 日目から約 5,300 req/s で頭打ちで、巡回
/// （login・Memories・画像 4 枚＝1 周 6 要求、約 520 周/秒）が半分を占め、投稿の後半が 7〜12 秒遅れて最終日に重なった。
/// 1 要求の得点は巡回 約 0.7、投稿する利用者 約 1.6。marie673 の「4 日目から 500 req/s」は 1 周の全要求の合計）：
/// asia の Memories の流量を asia の日（走行の何番目の投稿期間か）ごとに決める。`ISUREAL_HISTORY_RATE_BY_DAY`
/// （例 `0,0,0,0,300,100`＝1〜4 日目は無制限、5 日目 300 件/秒、6 番目＝最終日 100 件/秒。並びより後の日は最後の値）。
/// 未設定なら従来どおり。応答・認可は変えない（待つだけ）。巡回は closed-loop なので Memories を待たせると 1 周が遅くなる
static RATE_BY_DAY: LazyLock<Vec<Option<Duration>>> = LazyLock::new(|| {
    std::env::var("ISUREAL_HISTORY_RATE_BY_DAY")
        .map(|value| parse_rate_by_day(&value))
        .unwrap_or_default()
});

fn parse_rate_by_day(value: &str) -> Vec<Option<Duration>> {
    value
        .split(',')
        .map(|rate| {
            rate.trim()
                .parse::<f64>()
                .ok()
                .filter(|rate| *rate > 0.0)
                .map(|rate| Duration::from_secs_f64(1.0 / rate))
        })
        .collect()
}

/// asia の最後に開いた期間の日付と、走行の何日目か。日付が進まなければ（初期化の後の次の走行）1 日目に戻す
static ASIA_DAY: Mutex<(Option<chrono::NaiveDate>, usize)> = Mutex::new((None, 0));
static BY_DAY_NEXT: Mutex<Option<tokio::time::Instant>> = Mutex::new(None);

fn next_day(previous: (Option<chrono::NaiveDate>, usize), date: chrono::NaiveDate) -> usize {
    match previous.0 {
        Some(last) if date > last => previous.1 + 1,
        Some(last) if date == last => previous.1.max(1),
        _ => 1,
    }
}

fn interval_for_day(rates: &[Option<Duration>], day: usize) -> Option<Duration> {
    if day == 0 {
        return None;
    }
    rates.get(day - 1).or(rates.last()).copied().flatten()
}

/// 履歴系の要求を流量と固定遅延で待たせる（どちらも無効なら即座に返る）。地域を分けるときは asia だけ
pub async fn history_gate(region: &str) {
    if !throttled(region) {
        return;
    }
    let started = std::time::Instant::now();
    let mut waited = false;
    // 鍵は待つ前に放す（await をまたいで持たない）
    let day = if RATE_BY_DAY.is_empty() {
        0
    } else {
        ASIA_DAY.lock().unwrap().1
    };
    if let Some(interval) = interval_for_day(&RATE_BY_DAY, day) {
        let slot = {
            let mut next = BY_DAY_NEXT.lock().unwrap();
            let now = tokio::time::Instant::now();
            let slot = next.filter(|next| *next > now).unwrap_or(now);
            *next = Some(slot + interval);
            slot
        };
        tokio::time::sleep_until(slot).await;
        waited = true;
    }
    if let Some((interval, next)) = HISTORY_RATE.as_ref() {
        let slot = {
            let mut next = next.lock().unwrap();
            let now = tokio::time::Instant::now();
            let slot = if *next > now { *next } else { now };
            *next = slot + *interval;
            slot
        };
        tokio::time::sleep_until(slot).await;
        waited = true;
    }
    if !HISTORY_DELAY.is_zero() {
        tokio::time::sleep(*HISTORY_DELAY).await;
        waited = true;
    }
    if waited {
        crate::phase::HISTORY_GATE.since(started);
    }
}

/// 投稿期間が開いた（どの地域でも）。asia の日ごとの流量（RATE_BY_DAY）の日を進める。
/// E1027：日は RATE_BY_DAY が無くても数える（pack の読みの振り分け `ISUREAL_IMAGE_PACK_SPILL_DAYS` も見る）
pub fn mark_window_open(region: &str, local_date: chrono::NaiveDate) {
    if region == "asia" {
        let mut day = ASIA_DAY.lock().unwrap();
        *day = (Some(local_date), next_day(*day, local_date));
        // 日が変わったら、前の日の流量で先まで割り当てた枠を引き継がない
        *BY_DAY_NEXT.lock().unwrap() = None;
    }
}

/// asia の走行の何日目か（期間が開くたびに進む。最初の期間が開く前は 0）
pub fn asia_day() -> usize {
    ASIA_DAY.lock().unwrap().1
}

#[cfg(test)]
mod tests;
