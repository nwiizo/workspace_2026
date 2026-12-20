//! Services sharing REST response helpers still have distinct error bodies.
mod common;

use reqwest::StatusCode;
use serde_json::{Value, json};

#[tokio::test]
async fn missing_resources_keep_their_service_specific_error_shape() {
    let srv = common::spawn().await;
    let client = reqwest::Client::new();
    for (path, status, code, body) in [
        (
            "/apps/missing",
            StatusCode::BAD_REQUEST,
            "NotFoundException",
            json!({"Message": "app not found"}),
        ),
        (
            "/restapis/missing",
            StatusCode::NOT_FOUND,
            "NotFoundException",
            json!({"Type": "NotFoundException", "message": "rest api 'missing' not found"}),
        ),
        (
            "/-/vaults/missing",
            StatusCode::NOT_FOUND,
            "ResourceNotFoundException",
            json!({"code": "ResourceNotFoundException", "message": "vault not found", "type": "Client"}),
        ),
    ] {
        let response = client
            .get(format!("{}{path}", srv.endpoint))
            .send()
            .await
            .expect("GET");
        assert_eq!(response.status(), status, "{path}");
        assert_eq!(
            response.headers()["content-type"],
            "application/json",
            "{path}"
        );
        assert_eq!(response.headers()["x-amzn-errortype"], code, "{path}");
        assert_eq!(
            response.json::<Value>().await.expect("error JSON"),
            body,
            "{path}"
        );
    }
}
