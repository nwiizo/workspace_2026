//! 投稿の DB への書き込み：地域の門の下で期間を選び、行ロック→件数→INSERT を DB の関数1回で（画像の参照も同じトランザクションで）。
//! 地域の移動・行ロックの競合が続いたときの従来のトランザクションの経路も
use super::*;
use crate::state::OwnerState;
use crate::db::f64_to_numeric;

#[derive(sqlx::FromRow)]
pub(super) struct Window {
    pub(super) id: String,
    pub(super) starts_at: DateTime<Utc>,
    pub(super) on_time_deadline: DateTime<Utc>,
    pub(super) active: i64,
    pub(super) deleted: i64,
}

impl Window {
    fn of(active: &crate::posting_window::PostingWindow, count_active: i64, count_deleted: i64) -> Self {
        Self {
            id: active.id.clone(),
            starts_at: active.starts_at,
            on_time_deadline: active.on_time_deadline,
            active: count_active,
            deleted: count_deleted,
        }
    }
}

pub(super) type InsertedPost = (
    User,
    Window,
    DateTime<Utc>,
    String,
    Option<bigdecimal::BigDecimal>,
    Option<bigdecimal::BigDecimal>,
);

/// `isureal_insert_post_owner` の1行（o_code と、行ロックの下で読んだ利用者）
#[derive(sqlx::FromRow)]
pub(super) struct OwnerPostRow {
    o_code: String,
    o_active: Option<i64>,
    o_deleted: Option<i64>,
    #[sqlx(flatten)]
    user: User,
}

/// `isureal_insert_post_owner`（行ロック→件数→INSERT を DB の関数1回で）の呼び出し。実行する接続・トランザクションは呼び出し側
#[allow(clippy::too_many_arguments)]
fn owner_post_query<'q>(
    user_id: &'q str,
    region: &'q str,
    active: &'q crate::posting_window::PostingWindow,
    post_id: &'q str,
    image_id: &'q str,
    input: &'q CreatePostRequest,
    location: &'q PostLocation,
    latitude: &'q Option<bigdecimal::BigDecimal>,
    longitude: &'q Option<bigdecimal::BigDecimal>,
    posted_at: DateTime<Utc>,
) -> sqlx::query::QueryAs<'q, sqlx::Postgres, OwnerPostRow, sqlx::postgres::PgArguments> {
    sqlx::query_as(
        "SELECT * FROM isureal_insert_post_owner($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13)",
    )
    .bind(user_id)
    .bind(region)
    .bind(&active.id)
    .bind(active.local_date)
    .bind(post_id)
    .bind(image_id)
    .bind(&input.caption)
    .bind(&input.visibility)
    .bind(&location.kind)
    .bind(latitude)
    .bind(longitude)
    .bind(&location.locality)
    .bind(posted_at)
}

/// 状態の持ち主が有効なときの投稿の書き込み（ccarch-N8）。期間の行ロック（FOR SHARE）を取らない。
/// 期間は持ち主のメモリの地域の有効な期間、件数は DB（同じ利用者の投稿・削除は利用者行のロックで直列化）。
/// 地域の門を読みで持つ間に期間を選び、行ロック→件数→INSERT→COMMIT を DB の関数1回の自動コミットで行う。
/// 開始のコミットは門を書きで持つので、投稿のコミットは必ず期間の終了より前に起きる（従来と同じ保証）。
/// impl02 post-tx：従来は BEGIN・行ロック・件数・INSERT・COMMIT の5往復を、行ロックと接続を持ったまま行い、
/// asia1 の CPU 飽和で往復ごとに待った（PG 側は idle in transaction）。接続は門の前に取り、門の下で接続を待たない。
pub(super) async fn insert_post_ordered_by_owner(
    state: &OwnerState,
    db: &sqlx::PgPool,
    user_id: &str,
    image_id: &str,
    input: &CreatePostRequest,
    location: &PostLocation,
) -> Result<InsertedPost, Error> {
    // 地域はメモリの値で門を選び、関数が行ロックの下で同じ地域かを確かめる。違えば返った地域でやり直す。
    let Some(mut region) = state.user(user_id).map(|user| user.region) else {
        return Err(sqlx::Error::RowNotFound.into());
    };
    let latitude = f64_to_numeric(location.latitude);
    let longitude = f64_to_numeric(location.longitude);
    for _ in 0..3 {
        // post_tx_begin：この経路では BEGIN が無く、プールの接続待ちだけを測る
        let begin = crate::phase::POST_TX_BEGIN.timer();
        crate::replica::request_stage("post_db_acquire");
        let mut connection = db.acquire().await?;
        drop(begin);
        let gate = state
            .window_gate(&region)
            .ok_or_else(|| anyhow::anyhow!("unknown region"))?;
        crate::replica::request_stage("post_window_read");
        let read_gate = gate.read().await;
        let Some(active) = state.active_window(&region) else {
            return Err(new_api_error(StatusCode::CONFLICT, "post_slot_unavailable"));
        };
        let posted_at = DateTime::from_timestamp_micros(Utc::now().timestamp_micros())
            .ok_or_else(|| anyhow::anyhow!("invalid timestamp"))?;
        if posted_at < active.starts_at {
            return Err(new_api_error(StatusCode::CONFLICT, "post_slot_unavailable"));
        }
        let post_id = crate::row_id::new_row_id();
        // post_tx_commit：この経路では関数1回（行ロック→件数→INSERT→COMMIT、WAL の書き出し待ちを含む）を測る
        let commit = crate::phase::POST_TX_COMMIT.timer();
        crate::replica::request_stage("post_sql");
        let row = owner_post_query(user_id, &region, &active, &post_id, image_id, input, location, &latitude, &longitude, posted_at)
            .fetch_optional(&mut *connection)
            .await?;
        drop(commit);
        // 利用者が無い・退会済みは従来の fetch_one / status 判定と同じく RowNotFound
        let Some(OwnerPostRow {
            o_code,
            o_active,
            o_deleted,
            mut user,
        }) = row
        else {
            return Err(sqlx::Error::RowNotFound.into());
        };
        match o_code.as_str() {
            "ok" => {
                user.set_image_key()?;
                let window = Window::of(&active, o_active.unwrap_or_default(), o_deleted.unwrap_or_default());
                return Ok((user, window, posted_at, post_id, latitude, longitude));
            }
            "region" => {
                // 地域の移動がメモリへ反映される前：DB の地域の門と期間でやり直す
                region = user.region;
            }
            "busy" => {
                // 同じ利用者の別の書き込みが行ロックを持つ。門を放してから、門の外でロックが空くのを待つ
                drop(read_gate);
                crate::replica::request_stage("post_user_lock");
                sqlx::query("SELECT 1 FROM users WHERE id = $1 FOR NO KEY UPDATE")
                    .bind(user_id)
                    .execute(&mut *connection)
                    .await?;
            }
            _ => return Err(new_api_error(StatusCode::CONFLICT, "post_slot_unavailable")),
        }
    }
    // 地域の移動や行ロックの競合が続いたときは、従来のトランザクションの経路で同じ判定をする
    insert_post_ordered_by_owner_tx(state, db, user_id, image_id, input, location).await
}

/// 延長戦 (9)：`insert_post_ordered_by_owner` と同じ判定・同じ門で、画像の参照の INSERT を投稿と同じトランザクションに入れる。
/// 順序：（本体の PUT は呼び出し側で接続の外）→ 地域のプールの接続 → 地域の門（読み）→ BEGIN → 共有の勧告ロック → HEAD →
/// INSERT image_objects → isureal_insert_post_owner → 門の下で COMMIT。"region"・"busy" は rollback して（画像の行も消える）
/// やり直す。3 回で決まらなければ、参照を書込プールで入れてから従来の経路（`insert_post_ordered_by_owner_tx`）へ。
pub(super) async fn insert_post_with_image_by_owner(
    state: &OwnerState,
    db: &sqlx::PgPool,
    user_id: &str,
    image_id: &str,
    input: &CreatePostRequest,
    location: &PostLocation,
) -> Result<InsertedPost, Error> {
    let Some(mut region) = state.user(user_id).map(|user| user.region) else {
        return Err(sqlx::Error::RowNotFound.into());
    };
    let latitude = f64_to_numeric(location.latitude);
    let longitude = f64_to_numeric(location.longitude);
    for _ in 0..3 {
        let begin = crate::phase::POST_TX_BEGIN.timer();
        let mut connection = db.acquire().await?;
        drop(begin);
        let gate = state
            .window_gate(&region)
            .ok_or_else(|| anyhow::anyhow!("unknown region"))?;
        let read_gate = gate.read().await;
        let Some(active) = state.active_window(&region) else {
            return Err(new_api_error(StatusCode::CONFLICT, "post_slot_unavailable"));
        };
        let posted_at = DateTime::from_timestamp_micros(Utc::now().timestamp_micros())
            .ok_or_else(|| anyhow::anyhow!("invalid timestamp"))?;
        if posted_at < active.starts_at {
            return Err(new_api_error(StatusCode::CONFLICT, "post_slot_unavailable"));
        }
        let post_id = crate::row_id::new_row_id();
        let commit = crate::phase::POST_TX_COMMIT.timer();
        let mut tx = sqlx::Connection::begin(&mut *connection).await?;
        crate::image_blob::insert_ref_in(&mut tx, image_id, user_id).await?;
        let row = owner_post_query(user_id, &region, &active, &post_id, image_id, input, location, &latitude, &longitude, posted_at)
            .fetch_optional(&mut *tx)
            .await?;
        let Some(OwnerPostRow {
            o_code,
            o_active,
            o_deleted,
            mut user,
        }) = row
        else {
            tx.rollback().await?;
            return Err(sqlx::Error::RowNotFound.into());
        };
        match o_code.as_str() {
            "ok" => {
                // 門（読み）の下で commit する（期間の終了より前に投稿が確定する：従来の関数の自動コミットと同じ保証）
                tx.commit().await?;
                drop(commit);
                drop(read_gate);
                user.set_image_key()?;
                let window = Window::of(&active, o_active.unwrap_or_default(), o_deleted.unwrap_or_default());
                return Ok((user, window, posted_at, post_id, latitude, longitude));
            }
            "region" => {
                tx.rollback().await?;
                region = user.region;
            }
            "busy" => {
                tx.rollback().await?;
                drop(read_gate);
                sqlx::query("SELECT 1 FROM users WHERE id = $1 FOR NO KEY UPDATE")
                    .bind(user_id)
                    .execute(&mut *connection)
                    .await?;
            }
            _ => {
                tx.rollback().await?;
                return Err(new_api_error(StatusCode::CONFLICT, "post_slot_unavailable"));
            }
        }
    }
    crate::image_blob::insert_ref_standalone(db, &region, image_id, user_id).await?;
    insert_post_ordered_by_owner_tx(state, db, user_id, image_id, input, location).await
}

/// impl02 post-tx：`insert_post_ordered_by_owner` の関数1回の経路が地域の移動・行ロックの競合で決まらないときの従来の経路。
/// 状態の持ち主が有効なときの投稿の書き込み（ccarch-N8）。期間の行ロック（FOR SHARE）を取らない。
/// 期間は持ち主のメモリの地域の有効な期間、件数は同じトランザクションの SQL（同じ利用者の投稿・削除は行ロックで直列化）。
/// コミットは地域の門を読みで持ち、選んだ期間がまだ有効なことを確かめてから行う。開始のコミットは門を書きで持つので、
/// 投稿のコミットは必ず期間の終了より前に起きる（従来の FOR SHARE と同じ保証）。期間が変わっていたら新しい期間でやり直す。
pub(super) async fn insert_post_ordered_by_owner_tx(
    state: &OwnerState,
    db: &sqlx::PgPool,
    user_id: &str,
    image_id: &str,
    input: &CreatePostRequest,
    location: &PostLocation,
) -> Result<InsertedPost, Error> {
    for _ in 0..3 {
        let begin = crate::phase::POST_TX_BEGIN.timer();
        let mut tx = db.begin().await?;
        drop(begin);
        let mut user: User = sqlx::query_as(&crate::user::SELECT_USER_FOR_UPDATE_SQL)
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await?;
        if user.status != "active" {
            return Err(sqlx::Error::RowNotFound.into());
        }
        user.set_image_key()?;
        let Some(active) = state.active_window(&user.region) else {
            return Err(new_api_error(StatusCode::CONFLICT, "post_slot_unavailable"));
        };
        let (count_active, count_deleted): (i64, i64) = sqlx::query_as(
            r#"
   SELECT count(*) FILTER (WHERE p.deleted_at IS NULL), count(*) FILTER (WHERE p.deleted_at IS NOT NULL)
   FROM posts p JOIN posting_windows pw ON pw.id = p.posting_window_id
   WHERE p.author_id = $1 AND pw.local_date = $2
  "#,
        )
        .bind(user_id)
        .bind(active.local_date)
        .fetch_one(&mut *tx)
        .await?;
        let window = Window::of(&active, count_active, count_deleted);
        let posted_at = DateTime::from_timestamp_micros(Utc::now().timestamp_micros())
            .ok_or_else(|| anyhow::anyhow!("invalid timestamp"))?;
        if window.active != 0 || window.deleted >= 2 || posted_at < window.starts_at {
            return Err(new_api_error(StatusCode::CONFLICT, "post_slot_unavailable"));
        }
        let post_id = crate::row_id::new_row_id();
        let latitude = f64_to_numeric(location.latitude);
        let longitude = f64_to_numeric(location.longitude);
        sqlx::query(
            r#"
   INSERT INTO posts (id, author_id, posting_window_id, image_id, caption, visibility,
                      location_kind, latitude, longitude, locality, posted_at)
   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
  "#,
        )
        .bind(&post_id)
        .bind(user_id)
        .bind(&window.id)
        .bind(image_id)
        .bind(&input.caption)
        .bind(&input.visibility)
        .bind(&location.kind)
        .bind(&latitude)
        .bind(&longitude)
        .bind(&location.locality)
        .bind(posted_at)
        .execute(&mut *tx)
        .await?;
        let gate = state
            .window_gate(&user.region)
            .ok_or_else(|| anyhow::anyhow!("unknown region"))?;
        let _read = gate.read().await;
        if state.active_window(&user.region).map(|w| w.id) != Some(window.id.clone()) {
            // 期間が変わった（開始がコミットされた）：この期間には入れず、新しい期間でやり直す
            tx.rollback().await?;
            continue;
        }
        let commit = crate::phase::POST_TX_COMMIT.timer();
        tx.commit().await?;
        drop(commit);
        return Ok((user, window, posted_at, post_id, latitude, longitude));
    }
    Err(new_api_error(StatusCode::CONFLICT, "post_slot_unavailable"))
}
