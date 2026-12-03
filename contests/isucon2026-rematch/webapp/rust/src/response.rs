use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use crate::api_error::Error;

pub fn json<T: Serialize>(status: StatusCode, body: T) -> Result<Response, Error> {
    json_with_capacity(status, body, 128)
}

/// 容量は確保の目安だけ。長い文字列やエスケープで超えた場合も通常どおり伸ばす。
pub fn json_with_capacity<T: Serialize>(
    status: StatusCode,
    body: T,
    capacity: usize,
) -> Result<Response, Error> {
    let mut data = Vec::with_capacity(capacity);
    serde_json::to_writer(&mut data, &body)?;
    data.push(b'\n');
    blob(status, "application/json", data)
}

pub fn blob(status: StatusCode, content_type: &str, data: Vec<u8>) -> Result<Response, Error> {
    Ok((
        status,
        [(header::CONTENT_TYPE, content_type.to_owned())],
        data,
    )
        .into_response())
}

/// `Bytes` をそのまま本体にする（直近の本体のメモリから返すとき。複製しない）
pub fn blob_bytes(
    status: StatusCode,
    content_type: &str,
    data: bytes::Bytes,
) -> Result<Response, Error> {
    Ok((
        status,
        [(header::CONTENT_TYPE, content_type.to_owned())],
        data,
    )
        .into_response())
}

pub fn no_content(status: StatusCode) -> Result<Response, Error> {
    Ok(status.into_response())
}

#[cfg(test)]
mod tests;
