//! 投稿・期間・フィード・Memories・反応・画像・通知・友達申請・関係の経路
use std::sync::Arc;

use axum::Router;
use axum::middleware::{from_fn, from_fn_with_state};
use axum::routing::{delete, get, patch, post, put};

use super::Layers;
use crate::context::HandlerContext;
use crate::interaction_api::{comment, realmoji};
use crate::post_api::{
    create_post_handler, delete_post_handler, get_my_current_post_handler, get_post_handler,
    update_post_handler,
};
use crate::relationship_api::{
    block_handler, delete_friendship_handler, follow_handler, unblock_handler, unfollow_handler,
};

#[rustfmt::skip]
pub(super) fn routes(l: &Layers) -> Router<Arc<HandlerContext>> {
    let upload_slot = from_fn_with_state(l.context.clone(), crate::admission::asia_final_upload_slot);
    Router::new()
        .route("/api/posts", l.user(post(create_post_handler).route_layer(upload_slot).route_layer(from_fn(crate::post_api::early_post_sign))))
        .route("/api/posting-window/current", l.user(get(crate::posting_window_api::get_current_posting_window_handler)))
        .route("/api/posts/me/current", l.user(get(get_my_current_post_handler)))
        .route("/api/posts/{postId}", l.user(get(get_post_handler)))
        .route("/api/posts/{postId}", l.user(patch(update_post_handler)))
        .route("/api/posts/{postId}", l.user(delete(delete_post_handler)))
        .route("/api/feeds/{feed}", l.user(get(crate::feed_api::get_feed_handler)))
        .route("/api/memories", l.user(get(crate::memory_api::get_memories_handler)))
        .route("/api/memories/{date}", l.user(get(crate::memory_api::get_memories_by_date_handler)))
        .route("/api/posts/{postId}/comments", l.user(post(comment::create_comment_handler)))
        .route("/api/posts/{postId}/comments", l.user(get(comment::get_comments_handler)))
        .route("/api/comments/{commentId}", l.user(delete(comment::delete_comment_handler)))
        .route("/api/posts/{postId}/realmojis", l.user(post(realmoji::replace_real_moji_handler)))
        .route("/api/posts/{postId}/realmojis", l.user(get(realmoji::get_real_mojis_handler)))
        .route("/api/realmojis/{realMojiId}", l.user(delete(realmoji::delete_real_moji_handler)))
        .route("/api/images/{imageId}", get(crate::image_api::get_image_handler))
        .route("/api/notifications", l.user(get(crate::notification_api::get_notifications_handler)))
        .route("/api/friend-requests", l.user(post(crate::friend_request_api::create_friend_request_handler)))
        .route("/api/friend-requests/{requestId}/{action}", l.user(post(crate::friend_request_api::transition_friend_request_handler)))
        .route("/api/relationships/{kind}", l.user(get(crate::relationship_list_api::get_relationships_handler)))
        .route("/api/friendships/{userId}", l.user(delete(delete_friendship_handler)))
        .route("/api/follows/{userId}", l.user(put(follow_handler)))
        .route("/api/follows/{userId}", l.user(delete(unfollow_handler)))
        .route("/api/blocks/{userId}", l.user(put(block_handler)))
        .route("/api/blocks/{userId}", l.user(delete(unblock_handler)))
}
