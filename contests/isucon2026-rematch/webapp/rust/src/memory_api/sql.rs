//! Memories の DB の経路（持ち主のメモリ・初期データの pack で答えられないとき）：期間の投稿と、その反応をまとめて読む
use super::*;
use std::collections::HashMap;

use sqlx::postgres::PgArguments;
use sqlx::{Arguments, PgConnection};

use crate::comment::select_comments_with_author;
use crate::db::{args, in_placeholders};
use crate::interaction_api::comment::new_comment_response;
use crate::interaction_api::realmoji::new_real_moji_response;
use crate::post::select_posts_with_author;
use crate::post_api::new_post_response;
use crate::realmoji::select_current_real_mojis;

pub async fn list_memories(
    db: &mut PgConnection,
    user_id: &str,
    start: NaiveDate,
    end: NaiveDate,
    before_at: Option<DateTime<Utc>>,
    before_id: &str,
) -> Result<GetMemoriesResponse, Error> {
    let mut response = GetMemoriesResponse::default();
    if before_at.is_none() != before_id.is_empty() {
        return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_pagination"));
    }
    let posts = select_posts_with_author(
        &mut *db,
        r#"
  AND p.author_id = $1 AND w.local_date >= $2 AND w.local_date < $3
  AND ($4::timestamptz IS NULL OR (p.posted_at, p.id) < ($4, $5))
  ORDER BY p.posted_at DESC, p.id DESC LIMIT 51
 "#,
        args![user_id, start, end, before_at, before_id],
    )
    .await?;
    let mut items = Vec::with_capacity(posts.len());
    for post in &posts {
        let Some(author) = current_user(&post.author) else {
            continue;
        };
        items.push(MemoryPostResponse {
            create_post_response: new_post_response(&post.post, &author),
            realmojis: Vec::new(),
            comments: Vec::new(),
        });
    }
    response.has_more = items.len() > 50;
    if response.has_more {
        items.truncate(50);
    }
    load_memory_interactions(db, &mut items).await?;
    response.items = items;
    Ok(response)
}

async fn load_memory_interactions(
    db: &mut PgConnection,
    items: &mut [MemoryPostResponse],
) -> Result<(), Error> {
    if items.is_empty() {
        return Ok(());
    }
    let post_ids: Vec<String> = items
        .iter()
        .map(|item| item.create_post_response.id.clone())
        .collect();
    let item_by_post_id: HashMap<String, usize> = post_ids
        .iter()
        .enumerate()
        .map(|(i, post_id)| (post_id.clone(), i))
        .collect();

    let mut args = PgArguments::default();
    for post_id in &post_ids {
        args.add(post_id).map_err(|err| anyhow::anyhow!(err))?;
    }
    let reactions = select_current_real_mojis(
        &mut *db,
        &format!(
            "AND r.post_id IN ({}) ORDER BY r.created_at DESC, r.id DESC",
            in_placeholders(1, post_ids.len())
        ),
        args,
    )
    .await?;
    for reaction in &reactions {
        let Some(reactor) = current_user(&reaction.reactor) else {
            continue;
        };
        let item = &mut items[item_by_post_id[&reaction.real_moji.post_id]];
        if item.realmojis.len() < 50 {
            item.realmojis
                .push(new_real_moji_response(&reaction.real_moji, &reactor));
        }
    }

    let mut args = PgArguments::default();
    for post_id in &post_ids {
        args.add(post_id).map_err(|err| anyhow::anyhow!(err))?;
    }
    let comments = select_comments_with_author(
        &mut *db,
        &format!(
            "AND c.post_id IN ({}) ORDER BY c.created_at, c.id",
            in_placeholders(1, post_ids.len())
        ),
        args,
    )
    .await?;
    for comment in &comments {
        let Some(author) = current_user(&comment.author) else {
            continue;
        };
        let item = &mut items[item_by_post_id[&comment.comment.post_id]];
        if item.comments.len() < 50 {
            item.comments
                .push(new_comment_response(&comment.comment, &author));
        }
    }
    Ok(())
}

/// 延長戦 14：状態（持ち主・欧米の複製）があれば、利用者の表示名・プロフィール画像・状態を現在の値にそろえる。
/// 欧米の複製の DB は初期データのままなので、走行中のプロフィールの変更や退会を状態から当てる（SQL 版の
/// `u.status = 'active'` と同じく、退会した利用者は None）。状態が無いプロセス（asia2）では行の値のまま
pub(crate) fn current_user(user: &crate::user::User) -> Option<crate::user::User> {
    let Some(state) = crate::state::owner() else {
        return Some(user.clone());
    };
    let mut current = state.user(&user.id)?;
    if current.set_image_key().is_err() {
        return Some(user.clone());
    }
    Some(current)
}
