use std::collections::HashSet;

use sqlx::postgres::PgArguments;
use sqlx::{Arguments, Executor, PgConnection, Postgres};

use crate::api_error::Error;
use crate::db::{args, in_placeholders};
use crate::user::{get_user, user_columns_as};

pub(crate) use crate::post_model::PostPermissions;
pub use crate::post_model::{
    Friendship, POST_COLUMNS, Post, PostLocation, PostWithAuthor, ViewerContext,
};

pub async fn get_post<'c>(
    db: impl Executor<'c, Database = Postgres>,
    post_id: &str,
) -> Result<Post, Error> {
    let post = sqlx::query_as(&format!(
        r#"
  SELECT {POST_COLUMNS}
  FROM posts p JOIN posting_windows w ON w.id = p.posting_window_id
  WHERE p.id = $1 AND p.deleted_at IS NULL
 "#
    ))
    .bind(post_id)
    .fetch_one(db)
    .await?;
    Ok(post)
}

/// 読み取り専用の `get_post`：持ち主のメモリに有効な期間の投稿（投稿者がアクティブ）があればそれを返し、無ければ DB から。
/// メモリの投稿は DB の行と同じ値（コミット後の読み直しで入れる）。コメント・RealMoji の作成で、続く可否の判定（メモリ）と
/// 同じ投稿を DB から読み直す1往復を省く（refactor-R10）
pub async fn get_post_fast(db: &sqlx::PgPool, post_id: &str) -> Result<Post, Error> {
    if let Some(post) =
        crate::state::owner().and_then(|state| state.active_post_with_author(post_id))
    {
        return Ok(post.post);
    }
    get_post(db, post_id).await
}

pub async fn select_posts_with_author<'c>(
    db: impl Executor<'c, Database = Postgres>,
    conditions: &str,
    args: PgArguments,
) -> Result<Vec<PostWithAuthor>, Error> {
    let mut posts: Vec<PostWithAuthor> = sqlx::query_as_with(
        &format!(
            r#"
  SELECT {POST_COLUMNS}, {}
  FROM posts p
  JOIN posting_windows w ON w.id = p.posting_window_id
  JOIN users u ON u.id = p.author_id AND u.status = 'active'
  WHERE p.deleted_at IS NULL {conditions}"#,
            user_columns_as("u", "author")
        ),
        args,
    )
    .fetch_all(db)
    .await?;
    for post in &mut posts {
        post.author.set_image_key()?;
    }
    Ok(posts)
}

pub async fn get_post_with_author<'c>(
    db: impl Executor<'c, Database = Postgres>,
    post_id: &str,
) -> Result<PostWithAuthor, Error> {
    let posts = select_posts_with_author(db, "AND p.id = $1", args![post_id]).await?;
    match posts.into_iter().next() {
        Some(post) => Ok(post),
        None => Err(sqlx::Error::RowNotFound.into()),
    }
}

pub async fn load_viewer_context(
    db: &mut PgConnection,
    viewer_id: &str,
) -> Result<ViewerContext, Error> {
    // 状態の持ち主が有効なら文脈をすべてメモリで作る（ccarch-N6 段階(2b)。下の SQL と同じ結果）
    let owner = crate::state::owner();
    if let Some(state) = owner {
        if let Some(viewer) = state.viewer_context(viewer_id, true) {
            return Ok(viewer);
        }
        if state.user(viewer_id).is_none() {
            return Err(sqlx::Error::RowNotFound.into());
        }
    }
    let user = match owner {
        Some(state) => state
            .user_arc(viewer_id)
            .ok_or_else(|| Error::from(sqlx::Error::RowNotFound))?,
        None => std::sync::Arc::new(get_user(&mut *db, viewer_id).await?),
    };
    let mut viewer = ViewerContext {
        user,
        has_posted_today: false,
        friends: Default::default(),
        friends_of_friends: Default::default(),
        mutual_friends: Default::default(),
        blocked: Default::default(),
    };
    let cached = owner.and_then(|state| state.has_posted_today(&viewer.user));
    viewer.has_posted_today = match cached {
        Some(posted) => posted,
        None => {
            sqlx::query_scalar(
                r#"
  SELECT EXISTS(
    SELECT 1 FROM posts p
    JOIN posting_windows posted ON posted.id = p.posting_window_id
    JOIN posting_windows current ON current.region = $2 AND current.ended_at IS NULL
                                AND current.local_date = posted.local_date
    WHERE p.author_id = $1 AND p.deleted_at IS NULL
  )
 "#,
            )
            .bind(&viewer.user.id)
            .bind(&viewer.user.region)
            .fetch_one(&mut *db)
            .await?
        }
    };
    viewer.blocked = get_blocked_user_ids(&mut *db, &viewer.user.id).await?.into();
    let friends = get_friend_ids(&mut *db, &viewer.user.id).await?;
    if friends.is_empty() {
        return Ok(viewer);
    }
    for id in &friends {
        viewer.friends.insert(id.clone());
    }
    let query = format!(
        "SELECT user_low_id, user_high_id FROM friendships WHERE user_low_id IN ({}) OR user_high_id IN ({})",
        in_placeholders(1, friends.len()),
        in_placeholders(friends.len() + 1, friends.len())
    );
    let mut args = PgArguments::default();
    for id in friends.iter().chain(&friends) {
        args.add(id).map_err(|err| anyhow::anyhow!(err))?;
    }
    let friendships: Vec<Friendship> = sqlx::query_as_with(&query, args)
        .fetch_all(&mut *db)
        .await?;
    for friendship in friendships {
        if viewer.friends.contains(&friendship.user_low_id) {
            viewer
                .friends_of_friends
                .insert(friendship.user_high_id.clone());
            if friendship.user_high_id != viewer.user.id {
                *viewer
                    .mutual_friends
                    .entry(friendship.user_high_id.clone())
                    .or_default() += 1;
            }
        }
        if viewer.friends.contains(&friendship.user_high_id) {
            viewer
                .friends_of_friends
                .insert(friendship.user_low_id.clone());
            if friendship.user_low_id != viewer.user.id {
                *viewer
                    .mutual_friends
                    .entry(friendship.user_low_id.clone())
                    .or_default() += 1;
            }
        }
    }
    Ok(viewer)
}

pub async fn can_view_post(
    db: &mut PgConnection,
    viewer_id: &str,
    post_id: &str,
) -> Result<bool, Error> {
    Ok(post_permissions(db, viewer_id, post_id).await?.can_view)
}

/// プールの接続を借りる前に持ち主のメモリで判定し、決まらないときだけ接続を借りて `post_permissions` を使う（refactor-R14）。
/// 一覧（コメント・RealMoji）はメモリで答えられる場合も先に接続を借りていて、要求ごとにプールを取り合っていた。
pub(crate) async fn post_permissions_on_pool(
    db: &sqlx::PgPool,
    viewer_id: &str,
    post_id: &str,
) -> Result<PostPermissions, Error> {
    if let Some(permissions) =
        crate::state::owner().and_then(|state| state.post_permissions(viewer_id, post_id))
    {
        return Ok(permissions);
    }
    crate::replica::guard_read_sql_fallback()?;
    post_permissions(&mut *db.acquire().await?, viewer_id, post_id).await
}

pub(crate) async fn post_permissions(
    db: &mut PgConnection,
    viewer_id: &str,
    post_id: &str,
) -> Result<PostPermissions, Error> {
    // 状態の持ち主が有効で、投稿が有効な期間にあればメモリで判定する（ccarch-N6 段階(2c)。下の SQL と同じ判定）
    if let Some(permissions) =
        crate::state::owner().and_then(|state| state.post_permissions(viewer_id, post_id))
    {
        return Ok(permissions);
    }
    #[derive(sqlx::FromRow)]
    struct Context {
        own_post: bool,
        window_active: bool,
        visibility: String,
        has_posted_today: bool,
        blocked: bool,
        friend: bool,
        friend_of_friend: bool,
    }
    let context: Option<Context> = sqlx::query_as(
        r#"
  WITH friend_ids AS (
    SELECT CASE WHEN user_low_id = $1 THEN user_high_id ELSE user_low_id END AS id
    FROM friendships WHERE user_low_id = $1 OR user_high_id = $1
  )
  SELECT p.author_id = viewer.id AS own_post,
         w.ended_at IS NULL AS window_active, p.visibility,
         EXISTS (
           SELECT 1 FROM posts mine
           JOIN posting_windows posted ON posted.id = mine.posting_window_id
           JOIN posting_windows current ON current.region = viewer.region AND current.ended_at IS NULL
                                       AND current.local_date = posted.local_date
           WHERE mine.author_id = viewer.id AND mine.deleted_at IS NULL
         ) AS has_posted_today,
         EXISTS (
           SELECT 1 FROM block_relations b
           WHERE (b.blocker_id = viewer.id AND b.blocked_id = p.author_id)
              OR (b.blocker_id = p.author_id AND b.blocked_id = viewer.id)
         ) AS blocked,
         CASE WHEN p.author_id <> viewer.id AND p.visibility IN ('friends', 'friends_of_friends')
           THEN EXISTS (SELECT 1 FROM friend_ids WHERE id = p.author_id)
           ELSE false END AS friend,
         CASE WHEN p.author_id <> viewer.id AND p.visibility = 'friends_of_friends'
           THEN EXISTS (
             SELECT 1 FROM friend_ids f
             JOIN friendships edge ON edge.user_low_id = f.id OR edge.user_high_id = f.id
             WHERE edge.user_low_id = p.author_id OR edge.user_high_id = p.author_id
           ) ELSE false END AS friend_of_friend
  FROM posts p
  JOIN posting_windows w ON w.id = p.posting_window_id
  JOIN users author ON author.id = p.author_id AND author.status = 'active'
  JOIN users viewer ON viewer.id = $1 AND viewer.status = 'active'
  WHERE p.id = $2 AND p.deleted_at IS NULL
 "#,
    )
    .bind(viewer_id)
    .bind(post_id)
    .fetch_optional(db)
    .await?;
    let Some(context) = context else {
        return Ok(PostPermissions::default());
    };
    // Match ViewerContext::can_view, including the owner's historical-post exception.
    let can_view = context.own_post
        || (context.window_active
            && context.has_posted_today
            && !context.blocked
            && match context.visibility.as_str() {
                "public" => true,
                "friends" => context.friend,
                "friends_of_friends" => context.friend || context.friend_of_friend,
                _ => false,
            });
    let can_comment = can_view
        && context.window_active
        && if context.own_post {
            context.has_posted_today
        } else {
            context.visibility == "public" || context.friend
        };
    Ok(PostPermissions {
        can_view,
        can_comment,
    })
}

pub async fn get_friend_ids<'c>(
    db: impl Executor<'c, Database = Postgres>,
    user_id: &str,
) -> Result<Vec<String>, Error> {
    let friendships: Vec<Friendship> = sqlx::query_as(
        "SELECT user_low_id, user_high_id FROM friendships WHERE user_low_id = $1 OR user_high_id = $1",
    )
    .bind(user_id)
    .fetch_all(db)
    .await?;
    let mut ids = Vec::new();
    for friendship in friendships {
        if friendship.user_low_id == user_id {
            ids.push(friendship.user_high_id);
        } else {
            ids.push(friendship.user_low_id);
        }
    }
    Ok(ids)
}

pub async fn get_blocked_user_ids<'c>(
    db: impl Executor<'c, Database = Postgres>,
    user_id: &str,
) -> Result<HashSet<String>, Error> {
    let ids: Vec<String> = sqlx::query_scalar(
        r#"
  SELECT CASE WHEN blocker_id = $1 THEN blocked_id ELSE blocker_id END
  FROM block_relations WHERE blocker_id = $1 OR blocked_id = $1
 "#,
    )
    .bind(user_id)
    .fetch_all(db)
    .await?;
    Ok(ids.into_iter().collect())
}

#[cfg(test)]
mod tests;
