//! Errors a service turns into HTTP responses.

use std::sync::Arc;

use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use crate::pg::DbError;
use crate::upstream::UpstreamError;

#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("{0} not found")]
    NotFound(&'static str),
    #[error("bad request: {0}")]
    BadRequest(String),
    #[error("book {0} is out of stock")]
    OutOfStock(i64),
    #[error("the cart is empty")]
    EmptyCart,
    #[error("payment was declined")]
    Declined,
    #[error(transparent)]
    Db(#[from] DbError),
    #[error(transparent)]
    Upstream(#[from] UpstreamError),
    /// One failure handed to every request that waited for the same cache fill.
    #[error(transparent)]
    Shared(Arc<ApiError>),
}

impl ApiError {
    fn status(&self) -> StatusCode {
        match self {
            Self::NotFound(_) => StatusCode::NOT_FOUND,
            Self::BadRequest(_) => StatusCode::BAD_REQUEST,
            Self::OutOfStock(_) | Self::EmptyCart => StatusCode::CONFLICT,
            Self::Declined => StatusCode::PAYMENT_REQUIRED,
            // Pass a missing record or a conflict through; anything else is the upstream's failure.
            Self::Upstream(error) => match error.status() {
                Some(s) if s == StatusCode::NOT_FOUND || s == StatusCode::CONFLICT => s,
                _ => StatusCode::BAD_GATEWAY,
            },
            Self::Db(_) => StatusCode::INTERNAL_SERVER_ERROR,
            Self::Shared(inner) => inner.status(),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.status();
        if status.is_server_error() {
            eprintln!("{self}");
        }
        (status, self.to_string()).into_response()
    }
}
