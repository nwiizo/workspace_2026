//! 通知の応答の型。API（notification_api）とメモリ上の状態（state）の両方が使うので、
//! state が API のモジュールに依存して循環しないよう、ここに置く。

use chrono::{DateTime, Utc};
use serde::Serialize;

use crate::timefmt::rfc3339_nano;

#[derive(Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct GetNotificationsResponse {
    pub id: String,
    pub posting_window_id: String,
    pub region: String,
    #[serde(serialize_with = "rfc3339_nano")]
    pub created_at: DateTime<Utc>,
}
