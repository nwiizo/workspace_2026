//! HTTP calls from one service to another.

use std::future::Future;

use axum::body::Bytes;
use axum::response::{IntoResponse, Response};
use opentelemetry::trace::{FutureExt, TraceContextExt};
use reqwest::header::{CONTENT_TYPE, HeaderValue};
use reqwest::{Method, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;

use crate::telemetry;

#[derive(Debug, thiserror::Error)]
pub enum UpstreamError {
    #[error("{service}: {source}")]
    Transport {
        service: &'static str,
        source: reqwest::Error,
    },
    #[error("{service} answered {status}: {body}")]
    Status {
        service: &'static str,
        status: StatusCode,
        body: String,
    },
}

impl UpstreamError {
    /// The status the upstream answered with, if it answered.
    pub fn status(&self) -> Option<StatusCode> {
        match self {
            Self::Status { status, .. } => Some(*status),
            Self::Transport { .. } => None,
        }
    }
}

/// Another service, reached at `base` (for example `http://catalog:8080`).
#[derive(Debug, Clone)]
pub struct Upstream {
    name: &'static str,
    base: String,
    http: reqwest::Client,
}

impl Upstream {
    pub fn new(name: &'static str, base: &str, http: reqwest::Client) -> Self {
        Self {
            name,
            base: base.trim_end_matches('/').to_owned(),
            http,
        }
    }

    pub async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, UpstreamError> {
        let request = self.http.get(self.url(path));
        traced(self.name, &Method::GET, path, request, |r| self.call(r)).await
    }

    pub async fn send<B: Serialize, T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: &B,
    ) -> Result<T, UpstreamError> {
        let request = self.http.request(method.clone(), self.url(path)).json(body);
        traced(self.name, &method, path, request, |r| self.call(r)).await
    }

    /// Sends a request on unchanged and returns the answer as it came,
    /// whatever its status: the storefront of a read-only region uses it to
    /// hand writes to the primary region (step 3).
    pub async fn relay(
        &self,
        method: Method,
        path: &str,
        body: Bytes,
    ) -> Result<Relayed, UpstreamError> {
        let mut request = self.http.request(method.clone(), self.url(path));
        if !body.is_empty() {
            request = request.header(CONTENT_TYPE, "application/json").body(body);
        }
        traced(self.name, &method, path, request, |request| async move {
            let transport = |source| UpstreamError::Transport {
                service: self.name,
                source,
            };
            let response = request.send().await.map_err(transport)?;
            let status = response.status();
            let content_type = response.headers().get(CONTENT_TYPE).cloned();
            let body = response.bytes().await.map_err(transport)?;
            Ok(Relayed {
                status,
                content_type,
                body,
            })
        })
        .await
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    async fn call<T: DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<T, UpstreamError> {
        let transport = |source| UpstreamError::Transport {
            service: self.name,
            source,
        };
        let response = request.send().await.map_err(transport)?;
        let status = response.status();
        if !status.is_success() {
            let body = response.text().await.unwrap_or_default();
            return Err(UpstreamError::Status {
                service: self.name,
                status,
                body,
            });
        }
        response.json().await.map_err(transport)
    }
}

/// Runs `call` with `request`; with tracing on (step 1), inside a client span
/// whose context travels in the request's `traceparent` header.
async fn traced<T, F, Fut>(
    service: &str,
    method: &Method,
    path: &str,
    request: reqwest::RequestBuilder,
    call: F,
) -> Result<T, UpstreamError>
where
    F: FnOnce(reqwest::RequestBuilder) -> Fut,
    Fut: Future<Output = Result<T, UpstreamError>>,
{
    if !telemetry::enabled() {
        return call(request).await;
    }
    let (cx, headers) = telemetry::client_span(service, method.as_str(), path);
    let result = call(request.headers(headers))
        .with_context(cx.clone())
        .await;
    cx.span().end();
    result
}

/// An upstream's answer, passed on as it came.
#[derive(Debug)]
pub struct Relayed {
    pub status: StatusCode,
    pub content_type: Option<HeaderValue>,
    pub body: Bytes,
}

impl IntoResponse for Relayed {
    fn into_response(self) -> Response {
        let mut response = (self.status, self.body).into_response();
        if let Some(content_type) = self.content_type {
            response.headers_mut().insert(CONTENT_TYPE, content_type);
        }
        response
    }
}

/// One HTTP client for all upstreams of a service, keeping connections alive.
pub fn http_client() -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder().no_proxy().build()
}
