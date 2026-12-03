use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use crate::logger;

#[derive(Debug)]
pub struct ApiError {
    pub status: StatusCode,
    pub code: &'static str,
    pub abuse: Option<&'static str>,
}

#[derive(Clone, Copy)]
pub struct AbuseEvent(pub &'static str);

/// Internal GET retry marker; never taken from a caller-controlled header.
#[derive(Clone, Copy)]
pub(crate) struct ReadFromOwner;

#[derive(Debug)]
pub struct HttpError {
    pub status: StatusCode,
    pub message: String,
}

impl HttpError {
    pub fn new(status: StatusCode) -> HttpError {
        HttpError {
            status,
            message: status.canonical_reason().unwrap_or_default().to_owned(),
        }
    }

    pub fn wrap(status: StatusCode, err: impl std::fmt::Display) -> HttpError {
        HttpError {
            status,
            message: format!(
                "code={}, message={}, err={}",
                status.as_u16(),
                status.canonical_reason().unwrap_or_default(),
                err
            ),
        }
    }
}

#[derive(Debug)]
pub enum Error {
    Api(ApiError),
    Http(HttpError),
    Internal(anyhow::Error),
    ReadFromOwner,
}

#[derive(Serialize)]
struct ApiErrorResponse {
    error: String,
}

pub fn new_api_error(status: StatusCode, code: &'static str) -> Error {
    Error::Api(ApiError {
        status,
        code,
        abuse: None,
    })
}

pub fn new_abuse_error(status: StatusCode, code: &'static str, abuse: &'static str) -> Error {
    Error::Api(ApiError {
        status,
        code,
        abuse: Some(abuse),
    })
}

impl Error {
    pub fn is_no_rows(&self) -> bool {
        match self {
            Error::Internal(err) => {
                matches!(
                    err.downcast_ref::<sqlx::Error>(),
                    Some(sqlx::Error::RowNotFound)
                )
            }
            _ => false,
        }
    }
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Api(err) => write!(f, "{}", err.code),
            Error::Http(err) => write!(f, "{}", err.message),
            Error::Internal(err) => write!(f, "{err:#}"),
            Error::ReadFromOwner => write!(f, "replica_read_requires_owner"),
        }
    }
}

impl From<anyhow::Error> for Error {
    fn from(err: anyhow::Error) -> Error {
        Error::Internal(err)
    }
}

impl From<sqlx::Error> for Error {
    fn from(err: sqlx::Error) -> Error {
        Error::Internal(err.into())
    }
}

impl From<std::io::Error> for Error {
    fn from(err: std::io::Error) -> Error {
        Error::Internal(err.into())
    }
}

impl From<serde_json::Error> for Error {
    fn from(err: serde_json::Error) -> Error {
        Error::Internal(err.into())
    }
}

impl From<zip::result::ZipError> for Error {
    fn from(err: zip::result::ZipError) -> Error {
        Error::Internal(err.into())
    }
}

impl IntoResponse for Error {
    fn into_response(self) -> Response {
        if matches!(self, Self::ReadFromOwner) {
            let mut response = StatusCode::SERVICE_UNAVAILABLE.into_response();
            response.extensions_mut().insert(ReadFromOwner);
            return response;
        }
        let abuse = match &self {
            Error::Api(err) => err.abuse,
            _ => None,
        };
        let status = match &self {
            Error::Api(err) => err.status,
            Error::Http(err) => err.status,
            Error::Internal(_) => StatusCode::INTERNAL_SERVER_ERROR,
            Error::ReadFromOwner => StatusCode::SERVICE_UNAVAILABLE,
        };
        let message = self.to_string();
        if status.is_server_error() {
            logger::error("request failed", &message);
        }
        let body = ApiErrorResponse { error: message };
        // response::json と同じ形（JSON＋改行、application/json）。response は Error を返すので、
        // ここで response を使うと api_error ↔ response の循環になる。
        let mut response = match serde_json::to_vec(&body) {
            Ok(mut data) => {
                data.push(b'\n');
                (
                    status,
                    [(header::CONTENT_TYPE, "application/json".to_owned())],
                    data,
                )
                    .into_response()
            }
            Err(err) => {
                logger::error("failed to write error response", &err);
                status.into_response()
            }
        };
        if let Some(abuse) = abuse {
            response.extensions_mut().insert(AbuseEvent(abuse));
        }
        response
    }
}
