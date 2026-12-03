use super::*;
use crate::session_log::Record;

#[tokio::test]
#[ignore = "isolated process: ACK=auth, test session log and authority origins"]
async fn regional_auth_owner_supports_durable_generations() {
    assert_eq!(std::env::var("ISUREAL_REPLICATION_ACK").unwrap(), "auth");
    let path = std::path::PathBuf::from(std::env::var_os("ISUREAL_SESSION_LOG").unwrap());
    assert!(path.parent().unwrap().file_name().unwrap().to_string_lossy()
        .starts_with("regional-fresh-test-"));
    init_owner().await.unwrap();
    assert!(owner_configured());
    let generation = owner_generation().unwrap();
    let reopened = crate::session_log::SessionLog::open(path, Duration::ZERO).unwrap();
    assert_eq!(reopened.generation().as_deref(), Some(generation.as_str()));
}

async fn state() -> Arc<OwnerState> {
    let state = Arc::new(crate::state::replication::replica_state_for_test());
    for (id, region) in [("alice", "europe"), ("bob", "america"), ("carol", "asia")] {
        state
            .record_registered_user(crate::user::User {
                id: id.to_owned(),
                username: id.to_owned(),
                status: "active".to_owned(),
                region: region.to_owned(),
                ..crate::user::User::default()
            })
            .await;
    }
    state.mirror_session_record(Record::Login {
        user_id: "alice".to_owned(),
        token_hash: "b".repeat(64),
        created_at: Utc::now(),
    });
    state
}

fn owner(origins: BTreeMap<String, String>) -> Owner {
    Owner {
        origins,
        http: Client::builder(TokioExecutor::new()).build_http(),
        token: HeaderValue::from_static("test-only-session-authority-token-0000"),
        permits: tokio::sync::Semaphore::new(128),
    }
}

#[test]
fn authority_origins_reject_ambiguous_regions_credentials_and_paths() {
    assert!(parse_origins("europe=http://127.0.0.1:1,america=http://127.0.0.1:2").is_ok());
    for spec in [
        "",
        "asia=http://127.0.0.1:1",
        "europe=http://127.0.0.1:1",
        "europe=http://127.0.0.1:1,europe=http://127.0.0.1:2",
        "europe=http://user:pass@127.0.0.1:1,america=http://127.0.0.1:2",
        "europe=http://127.0.0.1:1/path,america=http://127.0.0.1:2",
    ] {
        assert!(parse_origins(spec).is_err());
    }
}

#[tokio::test]
async fn real_http_authority_checks_fresh_tokens_and_never_trusts_stale_owner_copy() {
    let dir = std::env::temp_dir().join(format!("regional-session-wire-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    let state = state().await;
    let generation = uuid::Uuid::new_v4().to_string();
    let mut origins = BTreeMap::new();
    let mut stores = BTreeMap::new();
    let mut servers = Vec::new();
    for region in ["europe", "america"] {
        let store = Arc::new(
            store::Store::open(dir.join(format!("{region}.log")), region.to_owned()).unwrap(),
        );
        store.reconcile(&generation).await.unwrap();
        store.applied(&generation);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        origins.insert(
            region.to_owned(),
            format!("http://{}", listener.local_addr().unwrap()),
        );
        let app = authority_router(AuthorityHttp {
            store: store.clone(),
            state: state.clone(),
            token: HeaderValue::from_static("test-only-session-authority-token-0000"),
        });
        servers.push(tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        }));
        stores.insert(region, store);
    }
    let mut owner = owner(origins);
    let first = "a".repeat(64);
    let second = "c".repeat(64);
    let initial = "b".repeat(64);
    assert!(
        owner
            .resolve_token(&state, &first, &generation)
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    // Login returns only after the regional log commits. There is no asynchronous
    // import or negative lookup cache for the immediately following owner call.
    owner
        .change(
            &owner.origins["europe"],
            &ChangeInput {
                generation: generation.clone(),
                user_id: "alice".to_owned(),
                hash: first.clone(),
                logout: false,
            },
        )
        .await
        .unwrap();
    let session = owner
        .resolve_token(&state, &first, &generation)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(session.user_id, "alice");
    // A new regional token is unknown at the owner. A valid home-region reply
    // must not wait for the unrelated authority's timeout.
    let stalled_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let stalled_origin = format!("http://{}", stalled_listener.local_addr().unwrap());
    servers.push(tokio::spawn(async move {
        let app = axum::Router::new().route(
            "/_internal/session/authority",
            axum::routing::get(|| async { std::future::pending::<StatusCode>().await }),
        );
        axum::serve(stalled_listener, app).await.unwrap();
    }));
    let original_origin = owner
        .origins
        .insert("america".to_owned(), stalled_origin)
        .unwrap();
    let available = tokio::time::timeout(
        Duration::from_secs(1),
        owner.resolve_token(&state, &first, &generation),
    )
    .await
    .expect("valid home-region authentication waited for the other region");
    assert_eq!(available.unwrap().unwrap().unwrap().user_id, "alice");
    owner.origins.insert("america".to_owned(), original_origin);
    assert!(
        state.session(&initial).is_some(),
        "the owner intentionally retains the stale snapshot"
    );
    assert!(
        owner
            .resolve_token(&state, &initial, &generation)
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    owner
        .change(
            &owner.origins["europe"],
            &ChangeInput {
                generation: generation.clone(),
                user_id: "alice".to_owned(),
                hash: second.clone(),
                logout: false,
            },
        )
        .await
        .unwrap();
    assert!(
        owner
            .resolve_token(&state, &first, &generation)
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    assert!(
        owner
            .resolve_token(&state, &second, &generation)
            .await
            .unwrap()
            .unwrap()
            .is_some()
    );
    let restarted = store::Store::open(dir.join("europe.log"), "europe".to_owned()).unwrap();
    restarted.applied(&generation);
    assert!(restarted.lookup(&state, &second, None).unwrap().is_some());
    let owner_log =
        crate::session_log::SessionLog::open(dir.join("owner.log"), Duration::ZERO).unwrap();
    state
        .pin_session_authority(&owner_log, "alice", "europe")
        .await
        .unwrap();
    for region in ["america", "asia"] {
        let mut moved = state.user("alice").unwrap();
        moved.region = region.to_owned();
        state.record_registered_user(moved).await;
        assert_eq!(
            owner
                .resolve_token(&state, &second, &generation)
                .await
                .unwrap()
                .unwrap()
                .unwrap()
                .region,
            region
        );
        // The stale initial token now appears to be an Asia token at the owner,
        // but it is still owned by Europe and must not bypass revocation there.
        assert_eq!(state.session(&initial).unwrap().region, region);
        assert!(
            owner
                .resolve_token(&state, &initial, &generation)
                .await
                .unwrap()
                .unwrap()
                .is_none()
        );
    }
    state.mirror_session_record(Record::Login {
        user_id: "carol".to_owned(),
        token_hash: "d".repeat(64),
        created_at: Utc::now(),
    });
    state
        .pin_session_authority(&owner_log, "carol", "asia")
        .await
        .unwrap();
    let mut carol = state.user("carol").unwrap();
    carol.region = "europe".to_owned();
    state.record_registered_user(carol).await;
    assert!(
        owner
            .resolve_token(&state, &"d".repeat(64), &generation)
            .await
            .is_none(),
        "original Asia authority must keep using the durable owner session"
    );
    owner
        .change(
            &owner.origins["europe"],
            &ChangeInput {
                generation: generation.clone(),
                user_id: "alice".to_owned(),
                hash: second.clone(),
                logout: true,
            },
        )
        .await
        .unwrap();
    assert!(
        owner
            .resolve_token(&state, &second, &generation)
            .await
            .unwrap()
            .unwrap()
            .is_none()
    );
    // A transport/epoch failure is retryable unavailability, never an invalid token.
    let wrong_generation = uuid::Uuid::new_v4().to_string();
    let err = owner
        .resolve_token(&state, &first, &wrong_generation)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(
        err.into_response().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    stores["europe"].suspend();
    let err = owner
        .resolve_token(&state, &initial, &generation)
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(
        err.into_response().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    let request = Request::builder()
        .uri(format!(
            "{}/_internal/session/authority?hash={first}&generation={generation}",
            owner.origins["europe"]
        ))
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        owner.http.request(request).await.unwrap().status(),
        StatusCode::FORBIDDEN
    );
    for server in servers {
        server.abort();
        let _ = server.await;
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test(start_paused = true)]
async fn owner_lookup_saturation_is_503_instead_of_a_cached_401() {
    let state = state().await;
    let owner = owner(BTreeMap::from([(
        "europe".to_owned(),
        "http://127.0.0.1:1".to_owned(),
    )]));
    let _all = owner.permits.acquire_many(128).await.unwrap();
    let error = owner
        .resolve_token(&state, &"a".repeat(64), "generation")
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(
        error.into_response().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}
