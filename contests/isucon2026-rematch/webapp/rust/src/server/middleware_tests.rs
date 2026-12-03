use super::*;
use std::io;
use axum::routing::{get, post, put};
use sqlx::postgres::PgPoolOptions;
use crate::config::Config;
use crate::ip_ban::IpBanList;
use axum::body::{Body, to_bytes};
use axum::http::Method;
use std::collections::HashMap;
use std::io::Write;
use std::sync::Mutex;
use std::time::{Duration, Instant};
use tower::ServiceExt;

#[derive(Clone, Default)]
struct Output(Arc<Mutex<Vec<u8>>>);

impl Write for Output {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn context() -> Arc<HandlerContext> {
    let context = Arc::new(HandlerContext {
        db: PgPoolOptions::new()
            .connect_lazy("postgres://test-only@127.0.0.1:1/unused")
            .unwrap(),
        config: Config {
            region: "asia".to_owned(),
            db_host: "127.0.0.1".to_owned(),
            db_port: "1".to_owned(),
            db_user: "test-only".to_owned(),
            db_password: String::new(),
            db_name: "unused".to_owned(),
            log_level: "info".to_owned(),
        },
        ip_bans: IpBanList::default(),
        window_version: tokio::sync::watch::channel(0).1,
    });
    context.ip_bans.set_test_snapshot(HashMap::new());
    context
}

pub(crate) fn owner_middleware_for_test(router: Router, prune: bool) -> Router {
    with_middleware(
        router,
        context(),
        ActionLog::new("error", io::sink()),
        None,
        None,
        None,
        prune,
    )
}

// Parent's exact layer chain, retained only for the performance comparison.
fn legacy_layers(
    router: Router,
    context: Arc<HandlerContext>,
    lane: Option<Arc<BulkLane>>,
) -> Router {
    router.layer(
        ServiceBuilder::new()
            .layer(from_fn(crate::frontend::access_log_middleware))
            .layer(from_fn(crate::request_drain::close_rejected_uploads))
            .layer(from_fn(crate::frontend::relay_middleware))
            .layer(from_fn_with_state(
                None::<tokio::runtime::Handle>,
                run_to_completion,
            ))
            .layer(from_fn_with_state(
                ActionLog::new("info", io::sink()),
                action_log_middleware,
            ))
            .layer(CatchPanicLayer::custom(recover))
            .layer(from_fn_with_state(context, ip_ban_middleware))
            .layer(from_fn_with_state(
                None::<Arc<crate::replica::Replica>>,
                crate::replica::dispatch,
            ))
            .layer(from_fn_with_state(lane, bulk_dispatch)),
    )
}

async fn result(router: &Router, method: Method, path: &str) -> (StatusCode, Vec<u8>) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("X-Client-IP", "203.0.113.9")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    (
        response.status(),
        to_bytes(response.into_body(), 65536)
            .await
            .unwrap()
            .to_vec(),
    )
}

#[tokio::test]
async fn pruning_preserves_responses_guard_logs_and_panic_recovery() {
    let mut previous = None;
    for prune in [false, true] {
        let output = Output::default();
        let context = context();
        let router = Router::new()
            .route(
                "/api/auth/login",
                post(|username: crate::action_log::Username| async move {
                    username.set("test-user");
                    StatusCode::UNAUTHORIZED
                }),
            )
            .route(
                "/api/me/profile-image",
                put(|| async { StatusCode::BAD_REQUEST }),
            )
            .route(
                "/api/images/{imageId}",
                get(|| async {
                    let mut response = StatusCode::FORBIDDEN.into_response();
                    response
                        .extensions_mut()
                        .insert(crate::api_error::AbuseEvent("invalid_signature"));
                    response
                }),
            )
            .route(
                "/panic",
                get(|| async {
                    panic!("middleware test panic");
                    #[allow(unreachable_code)]
                    StatusCode::OK
                }),
            );
        let router = with_middleware(
            router,
            context.clone(),
            ActionLog::new("info", output.clone()),
            None,
            None,
            None,
            prune,
        );
        let mut responses = Vec::new();
        for (method, path, expected) in [
            (Method::POST, "/api/auth/login", StatusCode::UNAUTHORIZED),
            (
                Method::PUT,
                "/api/me/profile-image",
                StatusCode::BAD_REQUEST,
            ),
            (Method::GET, "/api/images/id", StatusCode::FORBIDDEN),
            (Method::GET, "/missing", StatusCode::NOT_FOUND),
            (Method::GET, "/panic", StatusCode::INTERNAL_SERVER_ERROR),
        ] {
            let response = result(&router, method, path).await;
            assert_eq!(response.0, expected);
            responses.push(response);
        }
        context.ip_bans.set_test_snapshot(HashMap::from([(
            "203.0.113.9".to_owned(),
            chrono::Utc::now() + chrono::TimeDelta::hours(1),
        )]));
        let banned = result(&router, Method::POST, "/api/auth/login").await;
        assert_eq!(banned.0, StatusCode::FORBIDDEN);
        assert!(String::from_utf8_lossy(&banned.1).contains("ip_banned"));
        responses.push(banned);
        let logs = output.0.lock().unwrap().clone();
        let entries: Vec<serde_json::Value> = logs
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_slice(line).unwrap())
            .collect();
        for action in ["login", "put_profile_image", "get_image"] {
            assert!(
                entries.iter().any(|entry| entry["action"] == action),
                "{action}: {entries:?}"
            );
        }
        if let Some(expected) = &previous {
            assert_eq!(&(responses, logs), expected);
        } else {
            previous = Some((responses, logs));
        }
    }
}

#[tokio::test]
async fn pruning_keeps_enabled_replica_and_bulk_dispatch() {
    for prune in [false, true] {
        for replica_enabled in [false, true] {
            for bulk_enabled in [false, true] {
                let replica = replica_enabled
                    .then(|| crate::replica::test_replica("http://127.0.0.1:1".to_owned()));
                let lane = bulk_enabled.then(|| {
                    Arc::new(BulkLane {
                        handle: tokio::runtime::Handle::current(),
                        router: Router::new().route("/api/me/export", get(|| async { "bulk" })),
                        images: false,
                    })
                });
                let router = with_middleware(
                    Router::new()
                        .route("/_internal/probe", get(|| async { "owner" }))
                        .route("/api/me/export", get(|| async { "main" })),
                    context(),
                    ActionLog::new("error", io::sink()),
                    None,
                    replica,
                    lane,
                    prune,
                );
                let internal = result(&router, Method::GET, "/_internal/probe").await;
                assert_eq!(
                    internal.0,
                    if replica_enabled {
                        StatusCode::NOT_FOUND
                    } else {
                        StatusCode::OK
                    }
                );
                // The stale replica must relay rather than reaching either local handler.
                // Without a replica, a configured bulk lane must still handle export.
                let export = result(&router, Method::GET, "/api/me/export").await;
                if replica_enabled {
                    assert!(export.0.is_server_error());
                    assert_ne!(export.1, b"main");
                    assert_ne!(export.1, b"bulk");
                } else {
                    assert_eq!(
                        export,
                        (
                            StatusCode::OK,
                            if bulk_enabled {
                                b"bulk".to_vec()
                            } else {
                                b"main".to_vec()
                            }
                        )
                    );
                }
            }
        }
    }
}

#[tokio::test]
async fn pruning_keeps_detached_request_completion() {
    for prune in [false, true] {
        let entered = Arc::new(tokio::sync::Notify::new());
        let release = Arc::new(tokio::sync::Notify::new());
        let done = Arc::new(tokio::sync::Notify::new());
        let handler = {
            let (entered, release, done) = (entered.clone(), release.clone(), done.clone());
            move || {
                let (entered, release, done) = (entered.clone(), release.clone(), done.clone());
                async move {
                    entered.notify_one();
                    release.notified().await;
                    done.notify_one();
                    StatusCode::CREATED
                }
            }
        };
        let router = with_middleware(
            Router::new().route("/write", post(handler)),
            context(),
            ActionLog::new("error", io::sink()),
            None,
            None,
            None,
            prune,
        );
        let request = tokio::spawn(async move { result(&router, Method::POST, "/write").await });
        tokio::time::timeout(Duration::from_secs(1), entered.notified())
            .await
            .unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        release.notify_one();
        tokio::time::timeout(Duration::from_secs(1), done.notified())
            .await
            .unwrap();
    }
}

#[tokio::test]
#[ignore = "manual release comparison; no DB or network"]
async fn disabled_layers_release_comparison() {
    let context = context();
    for bulk_enabled in [false, true] {
        let make = |mode| {
            let lane = bulk_enabled.then(|| {
                Arc::new(BulkLane {
                    handle: tokio::runtime::Handle::current(),
                    router: Router::new(),
                    images: false,
                })
            });
            let router = Router::new().route("/probe", get(|| async { StatusCode::NO_CONTENT }));
            if mode == 0 {
                return legacy_layers(router, context.clone(), lane);
            }
            with_middleware(
                router,
                context.clone(),
                ActionLog::new("info", io::sink()),
                None,
                None,
                lane,
                mode == 2,
            )
        };
        let routers = [make(0), make(1), make(2)];
        for round in 0..7 {
            for mode in if round % 2 == 0 { [0, 1, 2] } else { [2, 1, 0] } {
                context.ip_bans.set_test_snapshot(HashMap::new());
                let start = Instant::now();
                for _ in 0..10_000 {
                    assert_eq!(
                        result(&routers[mode], Method::GET, "/probe").await.0,
                        StatusCode::NO_CONTENT
                    );
                }
                eprintln!(
                    "disabled_layers bulk={bulk_enabled} round={round} mode={mode} ns={}",
                    start.elapsed().as_nanos() / 10_000
                );
            }
        }
    }
}
