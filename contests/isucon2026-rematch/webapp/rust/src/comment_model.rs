//! コメントの型。DB の問い合わせ（comment）とメモリ上の状態（state）の両方が使うので、
//! comment が post の可否判定（state を呼ぶ）を使い、state が comment の型を使う循環にならないよう、型だけをここに置く（comment から再公開する）。

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use sqlx::postgres::PgRow;

use crate::user::User;

#[derive(Debug, Clone, Serialize, Deserialize, sqlx::FromRow)]
pub struct Comment {
    pub id: String,
    pub post_id: String,
    pub author_id: String,
    pub body: String,
    pub created_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone)]
pub struct CommentWithAuthor {
    pub comment: Comment,
    pub author: User,
}

impl FromRow<'_, PgRow> for CommentWithAuthor {
    fn from_row(row: &PgRow) -> sqlx::Result<CommentWithAuthor> {
        Ok(CommentWithAuthor {
            comment: Comment::from_row(row)?,
            author: User::from_row_with_prefix(row, "author")?,
        })
    }
}
