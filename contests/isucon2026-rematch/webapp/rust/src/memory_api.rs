use std::sync::Arc;

use axum::Extension;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Days, Months, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

use crate::api_error::{Error, new_api_error};
use crate::bind::{Bind, Bindable, Binder};
use crate::interaction_api::comment::CreateCommentResponse;
use crate::context::HandlerContext;

use crate::post_api::CreatePostResponse;
use crate::interaction_api::realmoji::ReplaceRealMojiResponse;
use crate::response::json_with_capacity;
use crate::session::Session;
use crate::timefmt::{parse_date_only, parse_year_month};

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct GetMemoriesRequest {
    #[serde(skip)]
    pub month: String,
    #[serde(skip)]
    pub before_posted_at: Option<DateTime<Utc>>,
    #[serde(skip)]
    pub before_id: String,
}

impl Bindable for GetMemoriesRequest {
    fn bind(&mut self, b: &Binder) -> Result<(), String> {
        b.query("month", &mut self.month)?;
        b.query("beforePostedAt", &mut self.before_posted_at)?;
        b.query("beforeId", &mut self.before_id)
    }
}

#[derive(Serialize)]
pub struct MemoryPostResponse {
    #[serde(flatten)]
    pub create_post_response: CreatePostResponse,
    pub realmojis: Vec<ReplaceRealMojiResponse>,
    pub comments: Vec<CreateCommentResponse>,
}

#[derive(Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GetMemoriesResponse {
    pub items: Vec<MemoryPostResponse>,
    pub has_more: bool,
}

pub(crate) fn memories_json(response: GetMemoriesResponse) -> Result<Response, Error> {
    // E578の月別応答は平均15.7KB。空ページは小さく保ち、件数で初期容量を見積もる。
    // 長い本文や多数の反応は通常のVecの伸長に任せ、初期確保は64KiBまでにする。
    let capacity = response
        .items
        .iter()
        .fold(128usize, |size, item| {
            size.saturating_add(1024).saturating_add(
                item.comments
                    .len()
                    .saturating_add(item.realmojis.len())
                    .saturating_mul(512),
            )
        })
        .min(64 * 1024);
    json_with_capacity(StatusCode::OK, response, capacity)
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct GetMemoriesByDateRequest {
    #[serde(skip)]
    pub date: String,
    #[serde(skip)]
    pub before_posted_at: Option<DateTime<Utc>>,
    #[serde(skip)]
    pub before_id: String,
}

impl Bindable for GetMemoriesByDateRequest {
    fn bind(&mut self, b: &Binder) -> Result<(), String> {
        b.param("date", &mut self.date)?;
        b.query("beforePostedAt", &mut self.before_posted_at)?;
        b.query("beforeId", &mut self.before_id)
    }
}

pub type GetMemoriesByDateResponse = GetMemoriesResponse;

pub async fn get_memories_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    Bind(input): Bind<GetMemoriesRequest>,
) -> Result<Response, Error> {
    let period = parse_year_month(&input.month).map(|start| (start, start + Months::new(1)));
    respond_memories(&h, &session.user_id, period, input.before_posted_at, &input.before_id).await
}

/// 月・日の両方の Memories：門を通ってから期間 [start, end) を検査し（不正なら 400）、そのページを、
/// 持ち主のメモリで答えられなければ DB から返す。
async fn respond_memories(
    h: &HandlerContext,
    user_id: &str,
    period: Option<(NaiveDate, NaiveDate)>,
    before_at: Option<DateTime<Utc>>,
    before_id: &str,
) -> Result<Response, Error> {
    crate::admission::history_gate(&h.config.region).await;
    let _history = crate::admission::history(&h.config.region).await;
    let Some((start, end)) = period else {
        return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_memory_period"));
    };
    if let Some(response) = memories_from_owner(user_id, start, end, before_at, before_id).await? {
        return memories_json(response);
    }
    // P2：持ち主が初期データの pack で答えられれば DB を読まない（ページングの形は memories_from_owner が検査済み）
    if let Some(response) =
        crate::history_pack::memories_json(user_id, start, end, before_at, before_id)
    {
        return response;
    }
    // 延長戦 15：欧米の履歴の複製で、走行中に投稿を変えた作者の、走行の日付を含む期間は手元の初期データに無いので中継する
    if crate::db::history_db_opt().is_some()
        && let Some(state) = crate::state::owner()
        && state.changed_in_run(user_id)
        && state.run_dates_overlap(start, end)
    {
        crate::phase::REPLICA_HISTORY_RELAY_RUN.record(std::time::Duration::ZERO);
        return Ok(history_relay_response());
    }
    let response = list_memories(
        &mut *crate::db::history_db(&h.db).acquire().await?,
        user_id,
        start,
        end,
        before_at,
        before_id,
    )
    .await?;
    if history_relay_needed(
        response
            .items
            .iter()
            .map(|item| item.create_post_response.id.as_str()),
    ) {
        return Ok(history_relay_response());
    }
    memories_json(response)
}

/// 延長戦 15（アドバイザー H5）：欧米の履歴の複製が手元の初期データで答えるとき、結果の投稿のどれかが走行中に
/// 読み直された（削除・コメントや RealMoji の変更。複製の gone_posts）なら、手元の値は古いので持ち主へ中継し直す
pub(crate) fn history_relay_needed<'a>(mut post_ids: impl Iterator<Item = &'a str>) -> bool {
    if crate::db::history_db_opt().is_none() {
        return false;
    }
    let Some(state) = crate::state::owner() else {
        return false;
    };
    post_ids.any(|id| state.is_gone_post(id))
}

/// 複製の dispatch が見て、同じ要求を持ち主へ中継し直す印（外へは出ない）
pub(crate) const HISTORY_RELAY_HEADER: &str = "x-isureal-history-relay";

pub(crate) fn history_relay_response() -> Response {
    let mut response = StatusCode::SERVICE_UNAVAILABLE.into_response();
    response.headers_mut().insert(
        HISTORY_RELAY_HEADER,
        axum::http::HeaderValue::from_static("1"),
    );
    response
}

/// T05：持ち主が有効で `ISUREAL_MEMORIES_MEM=1` ならメモリで答える（`list_memories` と同じ結果）。
/// ページングの検査は `list_memories` と同じ位置（期間の検査の後）で行う。
async fn memories_from_owner(
    user_id: &str,
    start: NaiveDate,
    end: NaiveDate,
    before_at: Option<DateTime<Utc>>,
    before_id: &str,
) -> Result<Option<GetMemoriesResponse>, Error> {
    let Some(state) = crate::state::owner() else {
        return Ok(None);
    };
    if before_at.is_none() != before_id.is_empty() {
        return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_pagination"));
    }
    state
        .memories_page(user_id, start, end, before_at, before_id)
        .await
}

pub async fn get_memories_by_date_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    Bind(input): Bind<GetMemoriesByDateRequest>,
) -> Result<Response, Error> {
    let period = parse_date_only(&input.date).map(|start| (start, start + Days::new(1)));
    respond_memories(&h, &session.user_id, period, input.before_posted_at, &input.before_id).await
}


mod sql;
pub use sql::list_memories;
