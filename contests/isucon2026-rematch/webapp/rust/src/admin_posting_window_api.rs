use std::sync::Arc;

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::api_error::{Error, new_api_error};
use crate::bind::{Bind, Bindable};
use crate::context::HandlerContext;
use crate::posting_window::PostingWindow;
use crate::response::json;
use crate::timefmt::{parse_date_only, rfc3339_nano};
use crate::user::valid_region;

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OpenPostingWindowRequest {
    pub region: String,
    pub local_date: String,
    pub on_time_seconds: Option<i64>,
}

impl Bindable for OpenPostingWindowRequest {}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct OpenPostingWindowResponse {
    pub id: String,
    pub region: String,
    pub local_date: String,
    #[serde(serialize_with = "rfc3339_nano")]
    pub starts_at: DateTime<Utc>,
    #[serde(serialize_with = "rfc3339_nano")]
    pub on_time_deadline: DateTime<Utc>,
}

/// 開始のコミットの後に、メモリへ入れた通知（利用者, 通知 ID）を DB の行として書く。
/// 参照（利用者・期間）は開始で確定済みなので、外部キーの検査（利用者の行ロック）は外す。
async fn insert_notifications(
    db: sqlx::PgPool,
    window_id: String,
    created_at: DateTime<Utc>,
    rows: Vec<(String, String)>,
) {
    let (user_ids, ids): (Vec<String>, Vec<String>) = rows.into_iter().unzip();
    let result = async {
        let mut tx = db.begin().await?;
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "INSERT INTO notifications (id, user_id, posting_window_id, created_at) \
             SELECT t.id, t.user_id, $3, $4 FROM unnest($1::text[], $2::text[]) AS t(id, user_id)",
        )
        .bind(&ids)
        .bind(&user_ids)
        .bind(&window_id)
        .bind(created_at)
        .execute(&mut *tx)
        .await?;
        tx.commit().await
    }
    .await;
    if let Err(err) = result {
        crate::logger::error("failed to insert notifications", &err);
    }
}

/// 地域の対象（その地域の有効な利用者）を守る勧告ロックの第1キー。第2キーは hashtext(地域)
const REGION_MEMBERS_LOCK: i32 = 0x5057;

/// 地域の対象を変える書き込み（登録・地域変更・退会）の前に、関係する地域の共有ロックを取る。
/// 開始（排他）とだけ競合し、書き込みどうしは並行する。行ロックを待つ書き込みは、行ロックを取った後に呼ぶ
/// （行ロック待ちの間に開始を止めない）。複数の地域は順に取る（開始は1地域しか持たないので待ちは循環しない）。
pub async fn lock_region_members(
    tx: &mut sqlx::PgConnection,
    regions: &[&str],
) -> Result<(), Error> {
    let mut regions = regions.to_vec();
    regions.sort_unstable();
    regions.dedup();
    for region in regions {
        sqlx::query("SELECT pg_advisory_xact_lock_shared($1, hashtext($2))")
            .bind(REGION_MEMBERS_LOCK)
            .bind(region)
            .execute(&mut *tx)
            .await?;
    }
    Ok(())
}

pub async fn open_posting_window_handler(
    State(h): State<Arc<HandlerContext>>,
    Bind(input): Bind<OpenPostingWindowRequest>,
) -> Result<Response, Error> {
    let region = &input.region;
    let local_date = match (valid_region(region), parse_date_only(&input.local_date)) {
        (true, Some(local_date)) => local_date,
        _ => {
            return Err(new_api_error(
                StatusCode::BAD_REQUEST,
                "invalid_posting_window",
            ));
        }
    };
    let seconds = input.on_time_seconds.unwrap_or(24 * 60 * 60);
    // 開始は利用者の要求と同じプールの空きを待たないよう、専用の小さなプールを使う（ccarch-N7）
    let db = admin_pool(&h.db);
    let started = std::time::Instant::now();
    let mut tx = db.begin().await?;
    let begun = started.elapsed();
    // 地域ごとの勧告ロックを排他で取る。同じ地域の開始どうしを直列化し（E29）、
    // その地域の対象を変える書き込み（登録・地域変更・退会、`lock_region_members` で共有ロック）を止めて
    // 通知の対象を開始時点に固定する。表ロック（LOCK TABLE users）は表示名・画像などの無関係な書き込みと、
    // その書き込みが待つ行ロックまで待ってしまい、最終日の開始が数秒かかった（#50484 europe 4.9秒で打ち切り）。
    sqlx::query("SELECT pg_advisory_xact_lock($1, hashtext($2))")
        .bind(REGION_MEMBERS_LOCK)
        .bind(region)
        .execute(&mut *tx)
        .await?;
    let locked = started.elapsed();
    let pool_busy = db.size().saturating_sub(db.num_idle() as u32);
    let owner_gate =
        crate::state::owner().and_then(|state| state.window_gate(region).map(|gate| (state, gate)));
    // 競合の確認・開始時刻・前の期間の終了・その日付の既存の確認・通知の対象を 1 文で行う（往復を減らす。
    // 最終日は DB の混雑で 1 文ごとに 10〜50ms かかった）。新しい期間の INSERT は、前の期間の終了を
    // 見てからでないと「地域に有効な期間は 1 つ」の一意索引に触れるので、別の文にする。
    // その日付の期間が無ければ、その日付の投稿は DB に無い＝件数は全員0（architect-cc の S01-cc）
    let (conflict, starts_at, date_taken, target_users): (
        bool,
        DateTime<Utc>,
        bool,
        Option<Vec<String>>,
    ) = sqlx::query_as(
        r#"
   WITH c AS (SELECT EXISTS(SELECT 1 FROM posting_windows WHERE region = $1 AND local_date >= $2) AS conflict),
        t AS (SELECT clock_timestamp() AS ts),
        u AS (UPDATE posting_windows SET ended_at = (SELECT ts FROM t)
              WHERE region = $1 AND ended_at IS NULL AND NOT (SELECT conflict FROM c) RETURNING 1)
   SELECT c.conflict, t.ts, EXISTS(SELECT 1 FROM posting_windows WHERE local_date = $2),
          CASE WHEN $3 AND NOT c.conflict
               THEN (SELECT coalesce(array_agg(id), '{}') FROM users WHERE region = $1 AND status = 'active') END
   FROM c, t
  "#,
    )
    .bind(region)
    .bind(local_date)
    .bind(owner_gate.is_some())
    .fetch_one(&mut *tx)
    .await?;
    if conflict {
        return Err(new_api_error(
            StatusCode::CONFLICT,
            "posting_window_conflict",
        ));
    }
    let ended = started.elapsed();
    let window_id = Uuid::new_v4().to_string();
    let on_time_deadline = starts_at + TimeDelta::nanoseconds(seconds.wrapping_mul(1_000_000_000));
    sqlx::query(
        r#"
   INSERT INTO posting_windows (id, region, local_date, starts_at, on_time_deadline)
   VALUES ($1, $2, $3, $4, $5)
  "#,
    )
    .bind(&window_id)
    .bind(region)
    .bind(local_date)
    .bind(starts_at)
    .bind(on_time_deadline)
    .execute(&mut *tx)
    .await?;
    let fresh_date = !date_taken;
    let notification_rows: Vec<(String, String)> = if owner_gate.is_some() {
        // 持ち主が有効なら、対象の利用者（勧告ロックの下で固定済み）だけを読み、通知 ID はここで作る。
        // SSE はメモリの通知（段階2g）から返すので、通知の行の INSERT はコミットの後に裏で行う。
        // E45〜E49 で asia の通知の INSERT（約5,300行）が日の境目の DB の混雑で 0.5〜1.8 秒かかり、
        // 最終日の約9秒から差し引かれていた。
        let user_ids = target_users.unwrap_or_default();
        let ts = format!("{:012x}", starts_at.timestamp_millis());
        user_ids
            .into_iter()
            .map(|user_id| {
                let random = Uuid::new_v4().to_string();
                let id = format!("{}-{}{}", &ts[..8], &ts[8..12], &random[13..]);
                (user_id, id)
            })
            .collect()
    } else {
        // 通知の行の外部キー（user_id→users、posting_window_id→posting_windows）は、この文の形で必ず満たされる
        // （利用者は同じ文で users から選び、期間は同じトランザクションで作った。利用者の行は物理削除されない）。
        // 検査は利用者ごとに users の行へ KEY SHARE のロックを書き、投稿の行ロックと重なると MultiXact になる。
        // この文の間だけ検査を外す。
        sqlx::query("SET LOCAL session_replication_role = replica")
            .execute(&mut *tx)
            .await?;
        // 通知 ID は先頭12桁に作成時刻（ミリ秒）を入れた UUID 形式にし、主キーのインデックスへまとめて追記されるようにする（E21）
        let rows = sqlx::query_as(
            r#"
   INSERT INTO notifications (id, user_id, posting_window_id, created_at)
   SELECT substr(t.ts, 1, 8) || '-' || substr(t.ts, 9, 4) || substr(gen_random_uuid()::text, 14), u.id, $2, $3
   FROM users u, (SELECT lpad(to_hex((extract(epoch FROM $3::timestamptz) * 1000)::bigint), 12, '0') AS ts) t
   WHERE u.region = $1 AND u.status = 'active'
   RETURNING user_id, id
  "#,
        )
        .bind(region)
        .bind(&window_id)
        .bind(starts_at)
        .fetch_all(&mut *tx)
        .await?;
        sqlx::query("SET LOCAL session_replication_role = origin")
            .execute(&mut *tx)
            .await?;
        rows
    };
    let notified = started.elapsed();
    let window = PostingWindow {
        id: window_id.clone(),
        region: region.clone(),
        local_date,
        starts_at,
        on_time_deadline,
        ended_at: None,
    };
    // 状態の持ち主が有効なら、コミットとメモリの期間の更新を地域の門（書き）の下で行う（ccarch-N8）。
    // 投稿は門（読み）の下で期間がまだ有効なことを確かめてからコミットするので、終わった期間には入らない。
    let committed = match owner_gate {
        Some((state, gate)) => {
            let rows_for_db = notification_rows.clone();
            // 門の下ではコミットとメモリの期間の差し替えだけを行い、DB を読まない。
            // 門を待つ投稿は DB 接続を持っているので、門の下で接続や件数のロックを待つと開始が止まる（E36 europe 17.5秒）。
            let committed = {
                let _write = gate.write().await;
                tx.commit().await?;
                // 通知は SSE を起こす前（期間の差し替えの前）にメモリへ入れる（段階2g。DB は読まない）。通知の表・日付・
                // 期間を 1 回の書きロックで入れ、ほかの地域の開始の `refresh_windows` に間で表を消させない（E867）
                state.open_window(
                    window.clone(),
                    notification_rows,
                    fresh_date.then_some(local_date),
                );
                started.elapsed()
            };
            // 期間はメモリで差し替え済み・SSE も起こしたので、件数・終わった期間の投稿の整理は応答を待たせず裏で行う。
            // その間、新しい日付の件数は追跡外として SQL で答え、終わった期間の投稿は有効な期間の判定で除かれる。
            // E38 で3地域の同時開始がこの読み直しのロックを順に待ち、開始の応答が 0.9〜2.0 秒になった。
            tokio::spawn(async move { state.refresh_windows().await });
            // 通知の行は利用者のプールで裏で書く（開始専用のプールは同時の開始のために空けておく）
            tokio::spawn(insert_notifications(
                h.db.clone(),
                window_id.clone(),
                starts_at,
                rows_for_db,
            ));
            committed
        }
        None => {
            tx.commit().await?;
            let committed = started.elapsed();
            crate::state::sync::after_window_write().await;
            committed
        }
    };
    crate::logger::info(&format!(
        "posting_window_open region={region} begin_ms={} lock_ms={} pool_busy={pool_busy} end_old_ms={} notify_ms={} commit_ms={} total_ms={}",
        begun.as_millis(),
        locked.as_millis(),
        ended.as_millis(),
        notified.as_millis(),
        committed.as_millis(),
        started.elapsed().as_millis()
    ));
    json(
        StatusCode::CREATED,
        OpenPostingWindowResponse {
            id: window.id,
            region: window.region,
            local_date: window.local_date.format("%Y-%m-%d").to_string(),
            starts_at: window.starts_at,
            on_time_deadline: window.on_time_deadline,
        },
    )
}

static ADMIN_POOL: std::sync::OnceLock<sqlx::PgPool> = std::sync::OnceLock::new();

/// 管理者の要求（セッションの照合と投稿期間の開始）だけが使う小さなプール（ccarch-N7、research C3）。
/// 利用者の要求でプールが埋まっていても待たない。最終日は3地域がほぼ同時に開始するので、3本を接続済みに保つ。
pub(crate) fn admin_pool(db: &sqlx::PgPool) -> sqlx::PgPool {
    ADMIN_POOL
        .get_or_init(|| {
            sqlx::postgres::PgPoolOptions::new()
                .test_before_acquire(false)
                .max_connections(4)
                .min_connections(3)
                .connect_lazy_with((*db.connect_options()).clone())
        })
        .clone()
}

#[cfg(test)]
mod tests;
