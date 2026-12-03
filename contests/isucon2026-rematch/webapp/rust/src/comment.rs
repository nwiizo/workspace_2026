use sqlx::postgres::PgArguments;
use sqlx::{Executor, PgConnection, Postgres};

use crate::api_error::Error;
use crate::post::post_permissions;
use crate::user::user_columns_as;

pub use crate::comment_model::{Comment, CommentWithAuthor};

pub async fn get_comment<'c>(
    db: impl Executor<'c, Database = Postgres>,
    id: &str,
) -> Result<Comment, Error> {
    let comment = sqlx::query_as(
        "SELECT id,post_id,author_id,body,created_at,deleted_at FROM comments WHERE id=$1",
    )
    .bind(id)
    .fetch_one(db)
    .await?;
    Ok(comment)
}

pub async fn select_comments_with_author<'c>(
    db: impl Executor<'c, Database = Postgres>,
    conditions: &str,
    args: PgArguments,
) -> Result<Vec<CommentWithAuthor>, Error> {
    let mut comments: Vec<CommentWithAuthor> = sqlx::query_as_with(
        &format!(
            r#"
  SELECT c.id, c.post_id, c.author_id, c.body, c.created_at, c.deleted_at, {}
  FROM comments c JOIN users u ON u.id = c.author_id AND u.status = 'active'
  WHERE c.deleted_at IS NULL {conditions}"#,
            user_columns_as("u", "author")
        ),
        args,
    )
    .fetch_all(db)
    .await?;
    for comment in &mut comments {
        comment.author.set_image_key()?;
    }
    Ok(comments)
}

pub async fn can_comment(
    db: &mut PgConnection,
    viewer_id: &str,
    post_id: &str,
) -> Result<bool, Error> {
    Ok(post_permissions(db, viewer_id, post_id).await?.can_comment)
}
