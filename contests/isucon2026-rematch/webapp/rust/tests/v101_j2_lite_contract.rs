//! J2-lite profile handler contract. No PostgreSQL connection or real credentials.
//! Whole-body reading and existing HTTP errors remain unchanged.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::Poll;

use axum::Extension;
use axum::body::{Body, to_bytes};
use axum::extract::State;
use axum::http::{Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use chrono::Utc;
use futures_util::stream;
use isureal::api_error::AbuseEvent;
use isureal::config::Config;
use isureal::ip_ban::IpBanList;
use isureal::profile_image_api::put_profile_image_handler;
use isureal::server::HandlerContext;
use isureal::session::Session;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

fn context() -> Arc<HandlerContext> {
    let db = PgPoolOptions::new().max_connections(1).connect_lazy_with(
        PgConnectOptions::new()
            .host("127.0.0.1")
            .port(9)
            .username("j2_test_only")
            .password("unused_test_only")
            .database("j2_test_only"),
    );
    let (_, window_version) = tokio::sync::watch::channel(0);
    Arc::new(HandlerContext {
        db,
        config: Config {
            region: "asia".into(),
            db_host: "127.0.0.1".into(),
            db_port: "9".into(),
            db_user: "j2_test_only".into(),
            db_password: "unused_test_only".into(),
            db_name: "j2_test_only".into(),
            log_level: "info".into(),
        },
        ip_bans: IpBanList::default(),
        window_version,
    })
}

fn session() -> Session {
    Session {
        region: "asia".into(),
        token: "test_only".into(),
        user_id: "test_only".into(),
        token_hash: "test_only".into(),
        created_at: Utc::now(),
    }
}

fn request(body: Body) -> Request<Body> {
    Request::builder()
        .method("PUT")
        .uri("/api/me/profile-image")
        .header(header::CONTENT_TYPE, "image/jpeg")
        .body(body)
        .unwrap()
}

async fn assert_invalid_image(response: Response) {
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response.extensions().get::<AbuseEvent>().unwrap().0,
        "invalid_image"
    );
    let data = to_bytes(response.into_body(), 4096).await.unwrap();
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&data).unwrap(),
        serde_json::json!({"error": "invalid_profile_image"}),
    );
}

#[tokio::test]
async fn content_type_error_does_not_poll_body() {
    let polls = Arc::new(AtomicUsize::new(0));
    let observed = polls.clone();
    let data = stream::poll_fn(move |_| {
        observed.fetch_add(1, Ordering::SeqCst);
        Poll::Ready(None::<Result<Bytes, io::Error>>)
    });
    let mut req = request(Body::from_stream(data));
    req.headers_mut()
        .insert(header::CONTENT_TYPE, "image/png".parse().unwrap());
    let response = put_profile_image_handler(State(context()), Extension(session()), req)
        .await
        .unwrap_err()
        .into_response();
    assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    assert!(response.extensions().get::<AbuseEvent>().is_none());
    assert_eq!(polls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn finite_invalid_image_keeps_abuse_event() {
    let response = put_profile_image_handler(
        State(context()),
        Extension(session()),
        request(Body::from("not a JPEG")),
    )
    .await
    .unwrap_err()
    .into_response();
    assert_invalid_image(response).await;
}

#[tokio::test]
async fn body_io_error_keeps_internal_error() {
    let data = stream::once(async { Err::<Bytes, _>(io::Error::other("synthetic_read_failure")) });
    let result = put_profile_image_handler(
        State(context()),
        Extension(session()),
        request(Body::from_stream(data)),
    )
    .await
    .unwrap_err();
    assert!(result.to_string().contains("failed to read request body"));
    let response = result.into_response();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert!(response.extensions().get::<AbuseEvent>().is_none());
}
