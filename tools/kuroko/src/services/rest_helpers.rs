//! Shared REST/JSON responses. AWS services differ in the casing of error fields.

use axum::Json;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};

use crate::aws_error::AwsError;

pub(crate) fn rest_json(status: StatusCode, body: &Value) -> Response {
    (status, Json(body)).into_response()
}

pub(crate) fn rest_error(err: AwsError) -> Response {
    error_response(err.status, &err.code, json!({ "Message": err.message }))
}

pub(crate) fn typed_rest_error(err: AwsError) -> Response {
    typed_error(err.status, &err.code, &err.message)
}

pub(crate) fn typed_error(status: StatusCode, code: &str, message: &str) -> Response {
    error_response(status, code, json!({ "Type": code, "message": message }))
}

pub(crate) fn error_response(status: StatusCode, code: &str, body: Value) -> Response {
    (status, [("x-amzn-errortype", code)], Json(body)).into_response()
}
