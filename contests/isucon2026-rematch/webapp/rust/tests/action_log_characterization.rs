use std::io::{self, Write};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::{ConnectInfo, State};
use axum::http::{Method, Request, StatusCode};
use axum::middleware::from_fn_with_state;
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use chrono::Utc;
use isureal::action_log::{ActionLog, Username, action_log_middleware};
use isureal::api_error::{new_abuse_error, new_api_error};
use isureal::session::Session;
use serde_json::{Value, json};
use tower::ServiceExt as _;

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Capture {
    fn entries(&self) -> Vec<Value> {
        let bytes = self.0.lock().unwrap();
        if bytes.is_empty() {
            return Vec::new();
        }
        assert_eq!(bytes.last(), Some(&b'\n'));
        bytes[..bytes.len() - 1]
            .split(|byte| *byte == b'\n')
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect()
    }
}

#[derive(Clone)]
struct Fixture {
    status: StatusCode,
    abuse: Option<&'static str>,
    username: Option<&'static str>,
    user_id: Option<&'static str>,
}

impl Fixture {
    fn status(status: StatusCode) -> Self {
        Self {
            status,
            abuse: None,
            username: None,
            user_id: None,
        }
    }
}

async fn fixture_response(State(fixture): State<Fixture>, username: Username) -> Response {
    if let Some(value) = fixture.username {
        username.set(value);
    }
    let mut response = match fixture.abuse {
        Some(abuse) => new_abuse_error(fixture.status, "fixture_error", abuse).into_response(),
        None => new_api_error(fixture.status, "fixture_error").into_response(),
    };
    if let Some(user_id) = fixture.user_id {
        response.extensions_mut().insert(Session {
            region: "asia".into(),
            token: "must-not-be-logged".into(),
            user_id: user_id.into(),
            token_hash: "must-not-be-logged-either".into(),
            created_at: Utc::now(),
        });
    }
    response
}

fn app(path: &str, level: &str, fixture: Fixture, capture: Capture) -> Router {
    Router::new()
        .route(path, any(fixture_response))
        .layer(from_fn_with_state(
            ActionLog::new(level, capture),
            action_log_middleware,
        ))
        .with_state(fixture)
}

fn request(method: Method, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("X-Client-IP", "192.0.2.12")
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn guard_failures_retain_their_complete_info_entries_at_debug_and_info() {
    for level in ["debug", "info"] {
        for (method, path, uri, status, action, abuse, username) in [
            (
                Method::POST,
                "/api/auth/login",
                "/api/auth/login",
                StatusCode::UNAUTHORIZED,
                "login",
                None,
                Some("alice"),
            ),
            (
                Method::PUT,
                "/api/me/profile-image",
                "/api/me/profile-image",
                StatusCode::BAD_REQUEST,
                "put_profile_image",
                Some("invalid_image"),
                None,
            ),
            (
                Method::GET,
                "/api/images/{imageId}",
                "/api/images/image-id?exp=1800000000&sig=bad",
                StatusCode::FORBIDDEN,
                "get_image",
                Some("invalid_signature"),
                None,
            ),
        ] {
            let capture = Capture::default();
            let response = app(
                path,
                level,
                Fixture {
                    status,
                    abuse,
                    username,
                    user_id: None,
                },
                capture.clone(),
            )
            .oneshot(request(method, uri))
            .await
            .unwrap();
            assert_eq!(response.status(), status);
            let mut expected = json!({
                "level": "info", "action": action, "status": status.as_u16(),
                "ip": "192.0.2.12", "user_id": null
            });
            if let Some(abuse) = abuse {
                expected["abuse"] = json!(abuse);
            }
            if action == "login" {
                expected["username"] = json!(username);
            }
            assert_eq!(capture.entries(), vec![expected], "{level}/{action}");
        }
    }
}

#[tokio::test]
async fn info_omits_ordinary_get_even_when_forbidden_but_retains_server_errors() {
    for (status, expected_count) in [
        (StatusCode::OK, 0),
        (StatusCode::FORBIDDEN, 0),
        (StatusCode::INTERNAL_SERVER_ERROR, 1),
    ] {
        let capture = Capture::default();
        app(
            "/api/images/{imageId}",
            "info",
            Fixture::status(status),
            capture.clone(),
        )
        .oneshot(request(Method::GET, "/api/images/id"))
        .await
        .unwrap();
        let entries = capture.entries();
        assert_eq!(entries.len(), expected_count);
        if expected_count == 1 {
            assert_eq!(
                entries[0],
                json!({"level":"error","action":"get_image","status":500,
                    "ip":"192.0.2.12","user_id":null})
            );
        }
    }
}

#[tokio::test]
async fn username_is_filtered_and_is_only_present_for_login_or_register() {
    for path in ["/api/auth/login", "/api/auth/register"] {
        for (username, expected) in [
            (None, Value::Null),
            (Some("alice"), json!("alice")),
            (Some("bad\nname"), Value::Null),
            (Some("bad name"), Value::Null),
        ] {
            let capture = Capture::default();
            let mut fixture = Fixture::status(StatusCode::UNAUTHORIZED);
            fixture.username = username;
            app(path, "info", fixture, capture.clone())
                .oneshot(request(Method::POST, path))
                .await
                .unwrap();
            assert_eq!(capture.entries()[0]["username"], expected);
        }
    }
    let capture = Capture::default();
    let mut fixture = Fixture::status(StatusCode::BAD_REQUEST);
    fixture.username = Some("alice");
    app("/api/me/profile-image", "info", fixture, capture.clone())
        .oneshot(request(Method::PUT, "/api/me/profile-image"))
        .await
        .unwrap();
    assert!(
        !capture.entries()[0]
            .as_object()
            .unwrap()
            .contains_key("username")
    );
}

#[tokio::test]
async fn action_logs_use_response_session_and_client_ip_without_exposing_tokens() {
    let capture = Capture::default();
    let mut fixture = Fixture::status(StatusCode::NO_CONTENT);
    fixture.user_id = Some("user-1");
    // E67 moved successful writes to debug; guard failures remain at info.
    app("/api/auth/logout", "info", fixture.clone(), capture.clone())
        .oneshot(request(Method::POST, "/api/auth/logout"))
        .await
        .unwrap();
    assert!(capture.entries().is_empty());
    let router = app("/api/auth/logout", "debug", fixture, capture.clone());
    let mut req = request(Method::POST, "/api/auth/logout");
    req.extensions_mut().insert(ConnectInfo(
        "198.51.100.25:4567".parse::<SocketAddr>().unwrap(),
    ));
    router.clone().oneshot(req).await.unwrap();
    let mut req = request(Method::POST, "/api/auth/logout");
    req.headers_mut().remove("X-Client-IP");
    req.extensions_mut().insert(ConnectInfo(
        "198.51.100.25:4567".parse::<SocketAddr>().unwrap(),
    ));
    router.oneshot(req).await.unwrap();
    assert_eq!(
        capture.entries(),
        vec![
            json!({"level":"debug","action":"logout","status":204,
                "ip":"192.0.2.12","user_id":"user-1"}),
            json!({"level":"debug","action":"logout","status":204,
                "ip":"198.51.100.25","user_id":"user-1"})
        ]
    );
}

#[tokio::test]
async fn parallel_requests_produce_one_complete_line_per_response() {
    let capture = Capture::default();
    let router = app(
        "/api/auth/login",
        "info",
        Fixture::status(StatusCode::UNAUTHORIZED),
        capture.clone(),
    );
    let mut tasks = tokio::task::JoinSet::new();
    for _ in 0..32 {
        let router = router.clone();
        tasks.spawn(async move {
            router
                .oneshot(request(Method::POST, "/api/auth/login"))
                .await
                .unwrap()
                .status()
        });
    }
    while let Some(result) = tasks.join_next().await {
        assert_eq!(result.unwrap(), StatusCode::UNAUTHORIZED);
    }
    let entries = capture.entries();
    assert_eq!(entries.len(), 32);
    assert!(entries.iter().all(|entry| entry
        == &json!({
            "level":"info","action":"login","status":401,
            "ip":"192.0.2.12","user_id":null,"username":null
        })));
}
