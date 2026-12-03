use std::borrow::Cow;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{Extensions, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::Response;

use crate::api_error::{Error, new_api_error};
use crate::context::HandlerContext;
pub use crate::ip_ban_store::IpBanList;

pub fn extract_client_ip(req: &Request) -> String {
    client_ip(req.headers(), req.extensions()).into_owned()
}

/// `extract_client_ip` と同じ値。X-Client-IP が UTF-8 なら確保しない（要求ごとの IP BAN の判定用）
pub fn client_ip<'a>(headers: &'a HeaderMap, extensions: &Extensions) -> Cow<'a, str> {
    if let Some(ip) = headers.get("X-Client-IP")
        && !ip.is_empty()
    {
        return String::from_utf8_lossy(ip.as_bytes());
    }
    match extensions.get::<ConnectInfo<SocketAddr>>() {
        Some(ConnectInfo(addr)) => Cow::Owned(addr.ip().to_string()),
        None => Cow::Borrowed(""),
    }
}

pub async fn ip_ban_middleware(
    State(h): State<Arc<HandlerContext>>,
    req: Request,
    next: Next,
) -> Result<Response, Error> {
    let ip = client_ip(req.headers(), req.extensions());
    let banned = h.ip_bans.banned(&h.db, &ip).await?;
    drop(ip);
    if banned {
        crate::request_drain::drain_rejected_request(req);
        return Err(new_api_error(StatusCode::FORBIDDEN, "ip_banned"));
    }
    Ok(next.run(req).await)
}
