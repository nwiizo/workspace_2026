use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

use axum::Extension;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use serde::{Deserialize, Serialize};

use crate::api_error::{Error, new_api_error};
use crate::bind::{Bind, Bindable, Binder};
use crate::context::HandlerContext;
use crate::post::{get_blocked_user_ids, get_friend_ids};
use crate::relationship::is_blocked;
use crate::relationship_list_api::{RelationshipUserResponse, new_relationship_user_response};
use crate::response::json;
use crate::search_text::normalize_search_text;
use crate::session::Session;
use crate::user::{USER_COLUMNS, User, valid_user_text};

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct SearchUsersRequest {
    #[serde(skip)]
    pub q: String,
    #[serde(skip)]
    pub before_username: String,
    #[serde(skip)]
    pub before_id: String,
}

impl Bindable for SearchUsersRequest {
    fn bind(&mut self, b: &Binder) -> Result<(), String> {
        b.query("q", &mut self.q)?;
        b.query("beforeUsername", &mut self.before_username)?;
        b.query("beforeId", &mut self.before_id)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SearchUsersResponse {
    pub items: Vec<RelationshipUserResponse>,
    pub has_more: bool,
}

#[derive(Default)]
struct SearchNameCache {
    entries: Mutex<HashMap<String, Arc<str>>>,
}

const SEARCH_NAME_CACHE_LIMIT: usize = 64_000;

impl SearchNameCache {
    fn normalized(&self, name: &str) -> Arc<str> {
        if let Some(value) = self.entries.lock().unwrap().get(name).cloned() {
            return value;
        }
        let normalized = Arc::from(normalize_search_text(name));
        let mut entries = self.entries.lock().unwrap();
        if let Some(value) = entries.get(name) {
            return Arc::clone(value);
        }
        if entries.len() >= SEARCH_NAME_CACHE_LIMIT {
            entries.clear();
        }
        entries.insert(name.to_owned(), Arc::clone(&normalized));
        normalized
    }

    fn matches(&self, name: &str, query: &str) -> bool {
        // ASCII is already NFC; default case folding only lowercases A-Z.
        // Registered usernames are lowercase ASCII and need no allocation here.
        if name.is_ascii() {
            return if name.bytes().any(|byte| byte.is_ascii_uppercase()) {
                name.to_ascii_lowercase().contains(query)
            } else {
                name.contains(query)
            };
        }
        self.normalized(name).contains(query)
    }
}

static SEARCH_NAME_CACHE: LazyLock<SearchNameCache> = LazyLock::new(SearchNameCache::default);

pub async fn search_users_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    Bind(input): Bind<SearchUsersRequest>,
) -> Result<Response, Error> {
    // 利用者の検索は新規登録の流れ（友達探し）なので、入場制御の枠を取る（E64、architect-fable H01-fable）
    if !valid_user_text(&input.q, 1, 100) {
        return Err(new_api_error(
            StatusCode::BAD_REQUEST,
            "invalid_relationship",
        ));
    }
    if input.before_username.is_empty() != input.before_id.is_empty() {
        return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_pagination"));
    }
    let viewer = &session.user_id;
    // 状態の持ち主が有効なら、利用者・ブロックをメモリから引き、DB 往復なしで同じ結果を返す。
    if let Some(state) = crate::state::owner() {
        let query = normalize_search_text(&input.q);
        let cursor = (!input.before_username.is_empty())
            .then_some((input.before_username.as_str(), input.before_id.as_str()));
        let users = state.search_users(viewer, cursor, &query, 51);
        return json(StatusCode::OK, search_users_response(users));
    }
    crate::replica::guard_read_sql_fallback()?;
    // 照合に使う3列だけを全件取り、一致した最大51人分だけ全列を取り直す（B8）。
    // 並び（username, id）・件数・ブロック除外の扱いは従来と同じ。
    let candidates: Vec<(String, String, String)> = sqlx::query_as("SELECT id, username, display_name FROM users WHERE status='active' AND id<>$1 AND ($2='' OR (username,id)>($2,$3)) ORDER BY username, id")
        .bind(viewer)
        .bind(&input.before_username)
        .bind(&input.before_id)
        .fetch_all(&h.db)
        .await?;
    let blocked = get_blocked_user_ids(&h.db, viewer).await?;
    let query = normalize_search_text(&input.q);
    let mut matched_ids = Vec::new();
    for (id, username, display_name) in &candidates {
        if !SEARCH_NAME_CACHE.matches(username, &query)
            && !SEARCH_NAME_CACHE.matches(display_name, &query)
        {
            continue;
        }
        if blocked.contains(id) {
            continue;
        }
        matched_ids.push(id.as_str());
        if matched_ids.len() == 51 {
            break;
        }
    }
    let mut full: HashMap<String, User> = HashMap::new();
    if !matched_ids.is_empty() {
        let rows: Vec<User> = sqlx::query_as(&format!(
            "SELECT {} FROM users WHERE id = ANY($1) AND status='active'",
            USER_COLUMNS.join(", ")
        ))
        .bind(&matched_ids)
        .fetch_all(&h.db)
        .await?;
        full.extend(rows.into_iter().map(|user| (user.id.clone(), user)));
    }
    let mut users = Vec::new();
    for id in matched_ids {
        let Some(mut user) = full.remove(id) else {
            continue;
        };
        user.set_image_key()?;
        users.push(user);
    }
    json(StatusCode::OK, search_users_response(users))
}

/// 一致した利用者（並び順どおり、最大51人、image_key 設定済み）から応答を作る
fn search_users_response(users: Vec<User>) -> SearchUsersResponse {
    let mut items: Vec<RelationshipUserResponse> = users
        .into_iter()
        .take(51)
        .map(|mut user| {
            if user.account_type != "certified_public" {
                user.bio = String::new();
            }
            new_relationship_user_response(&user)
        })
        .collect();
    let has_more = items.len() > 50;
    items.truncate(50);
    SearchUsersResponse { items, has_more }
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct GetUserRequest {
    #[serde(skip)]
    pub user_id: String,
}

impl Bindable for GetUserRequest {
    fn bind(&mut self, b: &Binder) -> Result<(), String> {
        b.param("userId", &mut self.user_id)
    }
}

pub type GetUserResponse = RelationshipUserResponse;

pub async fn get_user_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    Bind(input): Bind<GetUserRequest>,
) -> Result<Response, Error> {
    let viewer = &session.user_id;
    let mut user = match crate::state::sync::get_user_fast(&h.db, &input.user_id).await {
        Err(err) if err.is_no_rows() => {
            return Err(new_api_error(
                StatusCode::NOT_FOUND,
                "relationship_not_found",
            ));
        }
        result => result?,
    };
    // 持ち主の状態が有効なら、ブロックと友達は書き込みのコミット後に読み直したメモリの辺で答える
    // （検索・フィードの可否と同じ情報）。#50964 で DB の2往復が平均0.69秒・最大3.8秒かかっていた。
    let relation = crate::state::owner().map(|state| state.relation(viewer, &user.id));
    let blocked = match relation {
        Some((blocked, _)) => blocked,
        None => is_blocked(&h.db, viewer, &user.id).await?,
    };
    if blocked {
        return Err(new_api_error(
            StatusCode::NOT_FOUND,
            "relationship_not_found",
        ));
    }
    let friend = match relation {
        Some((_, friend)) => friend,
        None => get_friend_ids(&h.db, viewer).await?.contains(&user.id),
    };
    if user.account_type != "certified_public" && !friend {
        user.bio = String::new();
    }
    let response: GetUserResponse = new_relationship_user_response(&user);
    json(StatusCode::OK, response)
}

#[cfg(test)]
mod tests;
