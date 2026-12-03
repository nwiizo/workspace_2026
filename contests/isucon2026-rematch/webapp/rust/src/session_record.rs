//! 認証済みセッションの型。認証のミドルウェア（session）とメモリ上の状態（state）の両方が使うので、
//! state が session に依存して循環しないよう、型だけをここに置く（session から再公開する）。

use chrono::{DateTime, Utc};

#[derive(Debug, Clone, sqlx::FromRow)]
pub struct Session {
    #[sqlx(default)]
    pub region: String,
    #[sqlx(skip)]
    pub token: String,
    pub user_id: String,
    pub token_hash: String,
    pub created_at: DateTime<Utc>,
}
