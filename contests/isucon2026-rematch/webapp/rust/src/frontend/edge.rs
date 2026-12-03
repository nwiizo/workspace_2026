//! Public edge ingress preserves the nginx route split without a loopback hop
//! for local history reads. Port 8080 remains the existing replica endpoint.
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use axum::body::{Body, HttpBody as _};
use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use futures_util::StreamExt;
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;

use super::{RELAY_TIMEOUT, parse_routes, unavailable};
use crate::request_drain::ListenerKind;

const BODY_LIMIT: usize = 32 * 1024 * 1024;
const BODY_IDLE: Duration = Duration::from_secs(60);

pub(super) struct EdgeFrontend {
    http: Client<HttpConnector, Body>,
    origin: String,
    host: HeaderValue,
}

static EDGE: LazyLock<Option<EdgeFrontend>> = LazyLock::new(|| {
    if std::env::var("ISUREAL_EDGE_FRONTEND").as_deref() != Ok("1") {
        return None;
    }
    let region =
        std::env::var("ISUREAL_STATE_REPLICA_ID").expect("edge frontend requires replica ID");
    assert!(
        matches!(region.as_str(), "europe" | "america"),
        "invalid edge frontend region"
    );
    let origin = std::env::var("ISUREAL_STATE_FORWARD_TO").expect("edge frontend requires owner");
    let owner = parse_routes(&format!("/api/={origin}"))
        .expect("invalid edge frontend owner")
        .pop()
        .unwrap();
    let mut connector = HttpConnector::new();
    connector.set_connect_timeout(Some(RELAY_TIMEOUT));
    Some(EdgeFrontend {
        http: Client::builder(TokioExecutor::new())
            .pool_max_idle_per_host(256)
            .pool_idle_timeout(Duration::from_secs(300))
            .build(connector),
        origin: owner.origin,
        host: HeaderValue::from_str(&format!("{region}.isureal.internal")).unwrap(),
    })
});

pub(super) fn for_request(req: &Request) -> Option<&'static EdgeFrontend> {
    if req.extensions().get::<ListenerKind>() != Some(&ListenerKind::Direct) {
        return None;
    }
    EDGE.as_ref()
}

fn local_path(path: &str) -> bool {
    matches!(
        path,
        "/api/auth/login" | "/api/auth/logout" | "/api/me/export"
    ) || path.starts_with("/api/memories")
        || path.starts_with("/api/images/")
        || !path.starts_with("/api/")
}

fn body_error(status: StatusCode) -> Response {
    let mut response = status.into_response();
    response
        .headers_mut()
        .insert(header::CONNECTION, HeaderValue::from_static("close"));
    response
}

impl EdgeFrontend {
    pub(super) async fn dispatch(&self, mut req: Request, next: Next) -> Response {
        // The public peer cannot assert an internal identity, even when the
        // owner trusts this edge's source address. Match nginx's Host rewrite.
        req.headers_mut().remove("x-isureal-regional-auth");
        req.headers_mut()
            .remove(crate::session::RELAY_SESSION_HEADER);
        req.headers_mut().insert(header::HOST, self.host.clone());
        let declared = req
            .headers()
            .get(header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok())
            .and_then(|value| value.parse::<u64>().ok());
        if declared.is_some_and(|length| length > BODY_LIMIT as u64) {
            return body_error(StatusCode::PAYLOAD_TOO_LARGE);
        }
        if req.body().is_end_stream() {
            return self.route(req, next).await;
        }
        let failed = Arc::new(AtomicU16::new(0));
        let (done_tx, done_rx) = tokio::sync::oneshot::channel();
        let body = std::mem::replace(req.body_mut(), Body::empty());
        *req.body_mut() = bounded_body(body, failed.clone(), done_tx);
        let pending = self.route(req, next);
        tokio::pin!(pending);
        // An active upload may take longer than 60 seconds. Start the response
        // timeout only once its body has finished; each chunk has its own idle
        // deadline. Early rejections still return without collecting the tail.
        let response = tokio::select! {
            response = &mut pending => response,
            _ = done_rx => match tokio::time::timeout(RELAY_TIMEOUT, &mut pending).await {
                Ok(response) => response,
                Err(_) => StatusCode::GATEWAY_TIMEOUT.into_response(),
            },
        };
        match StatusCode::from_u16(failed.load(Ordering::Acquire)).ok() {
            Some(status) => body_error(status),
            None => response,
        }
    }

    async fn route(&self, req: Request, next: Next) -> Response {
        // Replica::dispatch forwards uncovered routes to the owner. Static
        // files belong to this public listener, as they did to edge nginx.
        if !req.uri().path().starts_with("/api/")
            && let Some(response) = super::static_response(&req)
        {
            return response;
        }
        // B（REPLICA_LOCAL=all）：複製が手元で返せる GET も複製の処理へ（鮮度の印・自分の書き込みの印・地域の
        // 確認の後に、返せなければ複製が持ち主へ中継する）。history では従来どおり下で持ち主へ直接
        if local_path(req.uri().path())
            || crate::replica::edge_local_read(req.method(), req.uri().path())
        {
            return next.run(req).await;
        }
        if req.uri().path() == "/api/posts"
            && let Some(edge) = crate::edge_post::public_handler()
        {
            return edge.handle(req).await;
        }
        // A request without a body has no upload progress to watch.
        if req.body().is_end_stream() {
            return tokio::time::timeout(RELAY_TIMEOUT, self.forward(req))
                .await
                .unwrap_or_else(|_| StatusCode::GATEWAY_TIMEOUT.into_response());
        }
        self.forward(req).await
    }

    async fn forward(&self, mut req: Request) -> Response {
        let path = req.uri().path_and_query().map_or("/", |path| path.as_str());
        let Ok(uri) = format!("{}{path}", self.origin).parse() else {
            return unavailable();
        };
        *req.uri_mut() = uri;
        crate::replica::strip_hop_headers(req.headers_mut());
        match self.http.request(req).await {
            Ok(response) => {
                let (mut parts, body) = response.into_parts();
                crate::replica::strip_hop_headers(&mut parts.headers);
                Response::from_parts(parts, Body::new(body))
            }
            Err(err) => {
                crate::logger::error("edge frontend relay failed", &err);
                unavailable()
            }
        }
    }
}

fn bounded_body(
    body: Body,
    failed: Arc<AtomicU16>,
    done: tokio::sync::oneshot::Sender<()>,
) -> Body {
    let state = (
        body.into_data_stream(),
        0usize,
        tokio::time::Instant::now() + BODY_IDLE,
        Some(done),
    );
    Body::from_stream(futures_util::stream::unfold(
        state,
        move |(mut stream, mut read, mut deadline, mut done)| {
            let failed = failed.clone();
            async move {
                done.as_ref()?;
                let chunk = tokio::time::timeout_at(deadline, stream.next()).await;
                let chunk = match chunk {
                    Ok(Some(Ok(chunk))) if chunk.len() <= BODY_LIMIT - read => {
                        if !chunk.is_empty() {
                            read += chunk.len();
                            deadline = tokio::time::Instant::now() + BODY_IDLE;
                        }
                        Ok(chunk)
                    }
                    Ok(None) => {
                        let _ = done.take().unwrap().send(());
                        return None;
                    }
                    Ok(Some(Err(err))) => Err(err),
                    other => {
                        let status = if other.is_err() {
                            StatusCode::REQUEST_TIMEOUT
                        } else {
                            StatusCode::PAYLOAD_TOO_LARGE
                        };
                        failed.store(status.as_u16(), Ordering::Release);
                        Err(axum::Error::new(std::io::Error::other(
                            status.as_str().to_owned(),
                        )))
                    }
                };
                if chunk.is_err() {
                    let _ = done.take().unwrap().send(());
                }
                Some((chunk, (stream, read, deadline, done)))
            }
        },
    ))
}
