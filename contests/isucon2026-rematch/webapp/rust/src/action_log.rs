use std::collections::HashMap;
use std::convert::Infallible;
use std::io::Write;
use std::net::SocketAddr;
use std::sync::{Arc, LazyLock, Mutex};

use axum::extract::{ConnectInfo, FromRequestParts, MatchedPath, Request, State};
use axum::http::Method;
use axum::http::request::Parts;
use axum::middleware::Next;
use axum::response::Response;
use serde_json::{Map, Value};

use crate::api_error::AbuseEvent;
use crate::session::Session;
use crate::user::USERNAME_PATTERN;

static ACTION_NAMES: LazyLock<HashMap<&str, &str>> = LazyLock::new(|| {
    HashMap::from([
        ("POST /api/initialize", "initialize"),
        ("POST /api/auth/register", "register"),
        ("POST /api/auth/login", "login"),
        ("POST /api/auth/logout", "logout"),
        ("GET /api/users", "search_users"),
        ("GET /api/users/{userId}", "get_user"),
        ("GET /api/me/export", "export_posts"),
        ("GET /api/me", "get_me"),
        ("PATCH /api/me", "update_me"),
        ("PUT /api/me/profile-image", "put_profile_image"),
        ("DELETE /api/me/profile-image", "delete_profile_image"),
        ("POST /api/me/account-deletion", "delete_account"),
        ("POST /api/posts", "create_post"),
        (
            "GET /api/posting-window/current",
            "get_current_posting_window",
        ),
        ("GET /api/posts/me/current", "get_my_current_post"),
        ("GET /api/posts/{postId}", "get_post"),
        ("PATCH /api/posts/{postId}", "update_post"),
        ("DELETE /api/posts/{postId}", "delete_post"),
        ("GET /api/feeds/{feed}", "get_feed"),
        ("GET /api/memories", "get_memories"),
        ("GET /api/memories/{date}", "get_memories_by_date"),
        ("POST /api/posts/{postId}/comments", "create_comment"),
        ("GET /api/posts/{postId}/comments", "get_comments"),
        ("DELETE /api/comments/{commentId}", "delete_comment"),
        ("POST /api/posts/{postId}/realmojis", "replace_real_moji"),
        ("GET /api/posts/{postId}/realmojis", "get_real_mojis"),
        ("DELETE /api/realmojis/{realMojiId}", "delete_real_moji"),
        ("GET /api/images/{imageId}", "get_image"),
        ("GET /api/notifications", "get_notifications"),
        ("POST /api/friend-requests", "create_friend_request"),
        (
            "POST /api/friend-requests/{requestId}/{action}",
            "transition_friend_request",
        ),
        ("GET /api/relationships/{kind}", "get_relationships"),
        ("DELETE /api/friendships/{userId}", "delete_friendship"),
        ("PUT /api/follows/{userId}", "follow"),
        ("DELETE /api/follows/{userId}", "unfollow"),
        ("PUT /api/blocks/{userId}", "block"),
        ("DELETE /api/blocks/{userId}", "unblock"),
        ("POST /api/admin/auth/login", "admin_login"),
        ("POST /api/admin/auth/logout", "admin_logout"),
        (
            "PUT /api/admin/users/{userId}/certification",
            "certify_user",
        ),
        (
            "DELETE /api/admin/users/{userId}/certification",
            "delete_user_certification",
        ),
        ("POST /api/admin/posting-window", "open_posting_window"),
    ])
});

/// 要求ごとに "METHOD route" の文字列を作らずに引けるよう、(method, route) をキーにした表
static ACTION_BY_ROUTE: LazyLock<HashMap<(&'static str, &'static str), &'static str>> =
    LazyLock::new(|| {
        ACTION_NAMES
            .iter()
            .filter_map(|(key, action)| Some((key.split_once(' ')?, *action)))
            .collect()
    });

fn action_name(method: &Method, route: Option<&MatchedPath>) -> Option<&'static str> {
    let names: &HashMap<(&str, &str), &'static str> = &ACTION_BY_ROUTE;
    names.get(&(method.as_str(), route?.as_str())).copied()
}

static LOG_LEVEL_RANKS: LazyLock<HashMap<&str, i32>> =
    LazyLock::new(|| HashMap::from([("debug", 0), ("info", 1), ("error", 2)]));

fn rank(level: &str) -> i32 {
    LOG_LEVEL_RANKS.get(level).copied().unwrap_or_default()
}

// from_fn の層は要求ごとに内側の層を複製するので、複製で確保しない形（順位の数と Arc）で持つ
#[derive(Clone)]
pub struct ActionLog {
    min_rank: i32,
    output: Arc<Mutex<dyn Write + Send>>,
}

impl ActionLog {
    pub fn new(min_level: &str, output: impl Write + Send + 'static) -> ActionLog {
        ActionLog {
            min_rank: rank(min_level),
            output: Arc::new(Mutex::new(output)),
        }
    }
}

#[derive(Clone, Default)]
pub struct Username(Arc<Mutex<Option<String>>>);

impl Username {
    pub fn set(&self, username: &str) {
        *self.0.lock().unwrap() = Some(username.to_owned());
    }

    fn get(&self) -> Option<String> {
        self.0.lock().unwrap().clone()
    }
}

impl<S: Send + Sync> FromRequestParts<S> for Username {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(parts
            .extensions
            .get::<Username>()
            .cloned()
            .unwrap_or_default())
    }
}

pub async fn action_log_middleware(
    State(action_log): State<ActionLog>,
    mut req: Request,
    next: Next,
) -> Response {
    let method = req.method().clone();
    let action = action_name(&method, req.extensions().get::<MatchedPath>());
    // ip は書き出すときだけ文字列にする（値は extract_client_ip と同じ）
    let ip_header = req
        .headers()
        .get("X-Client-IP")
        .filter(|ip| !ip.is_empty())
        .cloned();
    let peer = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip());
    // Username を使うのは login・register のハンドラだけ（ほかの経路では extractor が既定値を返し、記録もしない）
    let username = matches!(action, Some("login" | "register")).then(|| {
        let username = Username::default();
        req.extensions_mut().insert(username.clone());
        username
    });

    let response = if crate::sign_site::enabled() {
        crate::sign_site::scope(action.unwrap_or("other"), next.run(req)).await
    } else {
        next.run(req).await
    };
    let status = response.status().as_u16();
    if crate::qtrace::enabled()
        && let Some(session) = response.extensions().get::<Session>()
    {
        crate::qtrace::request(&session.user_id, action.unwrap_or("other"), status);
    }

    let level = if status >= 500 {
        "error"
    } else if (method == Method::GET
        && !(status == 403 && response.extensions().get::<AbuseEvent>().is_some()))
        // 成功（2xx・3xx）の非 GET は debug（info の既定では journald へ出さない。S02-fable、E67）。
        // guard が読む失敗（login 401・put_profile_image 400・get_image 403 など 4xx）と 5xx は従来どおり残す
        || status < 400
    {
        "debug"
    } else {
        "info"
    };
    if rank(level) < action_log.min_rank {
        return response;
    }

    let ip = match (ip_header, peer) {
        (Some(ip), _) => String::from_utf8_lossy(ip.as_bytes()).into_owned(),
        (None, Some(peer)) => peer.to_string(),
        (None, None) => String::new(),
    };
    let mut entry = Map::new();
    entry.insert("level".to_owned(), level.into());
    entry.insert("action".to_owned(), Value::Null);
    entry.insert("status".to_owned(), status.into());
    entry.insert("ip".to_owned(), ip.into());
    entry.insert("user_id".to_owned(), Value::Null);
    if let Some(action) = action {
        entry.insert("action".to_owned(), action.into());
    }
    if let Some(session) = response.extensions().get::<Session>() {
        entry.insert("user_id".to_owned(), session.user_id.clone().into());
    }
    if let Some(abuse) = response.extensions().get::<AbuseEvent>() {
        entry.insert("abuse".to_owned(), abuse.0.into());
    }
    if action == Some("login") || action == Some("register") {
        entry.insert("username".to_owned(), Value::Null);
        if let Some(username) = username.and_then(|username| username.get())
            && USERNAME_PATTERN.is_match(&username)
        {
            entry.insert("username".to_owned(), username.into());
        }
    }
    if let Ok(mut line) = serde_json::to_vec(&entry) {
        line.push(b'\n');
        let _ = action_log.output.lock().unwrap().write_all(&line);
    }
    response
}
