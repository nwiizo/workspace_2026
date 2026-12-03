//! Opt-in durable session authorities at the user's home region. Replica state
//! still owns user status and permissions; a regional token never bypasses them.
mod store;
#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use anyhow::{Context, ensure};
use axum::body::{Body, to_bytes};
use axum::extract::{Query, State};
use axum::http::{HeaderMap, HeaderValue, Request, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use hyper_util::client::legacy::{Client, connect::HttpConnector};
use hyper_util::rt::TokioExecutor;
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

use crate::api_error::{Error, new_api_error};
use crate::session::Session;
use crate::state::OwnerState;

const TOKEN_HEADER: &str = "x-isureal-replication-token";
const TIMEOUT: Duration = Duration::from_secs(3);
static OWNER: OnceLock<Owner> = OnceLock::new();
static LOCAL: tokio::sync::OnceCell<Arc<store::Store>> = tokio::sync::OnceCell::const_new();

struct Owner {
    origins: BTreeMap<String, String>,
    http: Client<HttpConnector, Body>,
    token: HeaderValue,
    permits: tokio::sync::Semaphore,
}

fn unavailable() -> Error {
    new_api_error(
        StatusCode::SERVICE_UNAVAILABLE,
        "session_authority_unavailable",
    )
}
fn invalid_session() -> Error {
    new_api_error(StatusCode::UNAUTHORIZED, "invalid_session")
}

fn token() -> anyhow::Result<HeaderValue> {
    let token = std::env::var("ISUREAL_REPLICATION_TOKEN")
        .context("session authority requires replication token")?;
    ensure!(token.len() >= 32, "session authority token is too short");
    token
        .parse()
        .context("invalid session authority token header")
}

fn parse_origins(spec: &str) -> anyhow::Result<BTreeMap<String, String>> {
    let mut origins = BTreeMap::new();
    for pair in spec.split(',') {
        let (region, origin) = pair
            .split_once('=')
            .context("expected region=http://host:port")?;
        ensure!(
            matches!(region, "europe" | "america"),
            "unsupported session authority region"
        );
        let uri: Uri = origin.parse().context("invalid session authority origin")?;
        ensure!(
            uri.scheme_str() == Some("http")
                && uri.authority().is_some_and(|a| !a.as_str().contains('@'))
                && uri.path_and_query().is_none_or(|p| p.as_str() == "/"),
            "session authority requires an HTTP origin without path or credentials"
        );
        ensure!(
            origins
                .insert(region.to_owned(), origin.trim_end_matches('/').to_owned())
                .is_none(),
            "duplicate session authority region"
        );
    }
    ensure!(
        origins.len() == 2,
        "configure both europe and america session authorities"
    );
    Ok(origins)
}

/// Runs inside the owner OnceCell initialization, before publishing any state.
pub(crate) async fn init_owner() -> anyhow::Result<()> {
    let Some(spec) = std::env::var("ISUREAL_SESSION_AUTHORITY_ORIGINS")
        .ok()
        .filter(|v| !v.is_empty())
    else {
        return Ok(());
    };
    ensure!(
        std::env::var_os("ISUREAL_SESSION_AUTHORITY_LOG").is_none(),
        "owner and regional authority must be separate processes"
    );
    ensure!(
        std::env::var("ISUREAL_REPLICATION_ACK")
            .ok()
            .is_none_or(|v| matches!(v.as_str(), "sync" | "auth")),
        "regional sessions require ACK=sync or auth for user status and initialize"
    );
    ensure!(
        std::env::var("ISUREAL_STATE_REPLICAS").is_ok_and(|value| !value.trim().is_empty()),
        "regional sessions require state replication"
    );
    let log = crate::session_log::log().context("regional sessions require owner session log")?;
    log.ensure_generation()
        .await
        .map_err(|_| anyhow::anyhow!("cannot persist session generation"))?;
    let mut connector = HttpConnector::new();
    connector.set_nodelay(true);
    let owner = Owner {
        origins: parse_origins(&spec)?,
        http: Client::builder(TokioExecutor::new())
            .pool_max_idle_per_host(64)
            .build(connector),
        token: token()?,
        permits: tokio::sync::Semaphore::new(128),
    };
    let _ = OWNER.set(owner);
    Ok(())
}

pub(crate) async fn init_local(region: &str) -> anyhow::Result<()> {
    let Some(path) = std::env::var_os("ISUREAL_SESSION_AUTHORITY_LOG") else {
        return Ok(());
    };
    ensure!(
        !crate::config::state_owner_wanted(),
        "regional authority cannot be the state owner"
    );
    ensure!(
        matches!(region, "europe" | "america"),
        "unsupported regional authority"
    );
    ensure!(
        std::env::var("ISUREAL_REPLICA_LOCAL")
            .is_ok_and(|value| matches!(value.as_str(), "seq" | "history" | "all")),
        "regional sessions require home-region-only reads"
    );
    ensure!(
        std::env::var("ISUREAL_SESSION_LOOKUP_LISTEN")
            .ok()
            .and_then(|value| value.parse::<std::net::SocketAddr>().ok())
            .is_some(),
        "regional sessions require the session lookup listener"
    );
    token()?;
    LOCAL
        .get_or_try_init(|| async {
            store::Store::open(path.into(), region.to_owned()).map(Arc::new)
        })
        .await?;
    ensure!(
        LOCAL.get().is_some_and(|local| local.region == region),
        "regional authority configuration changed"
    );
    Ok(())
}

pub(crate) fn owner_generation() -> Option<String> {
    OWNER.get()?;
    crate::session_log::log()?.generation()
}

pub(crate) fn validate_replica_regions<'a>(
    regions: impl Iterator<Item = &'a str>,
) -> anyhow::Result<()> {
    if let Some(owner) = OWNER.get() {
        let regions: Vec<_> = regions.collect();
        for region in owner.origins.keys() {
            ensure!(
                regions.iter().filter(|value| **value == region).count() == 1,
                "regional sessions require exactly one replica per authority region"
            );
        }
    }
    Ok(())
}

pub(crate) async fn reset_owner_generation() -> Result<(), Error> {
    if OWNER.get().is_some() {
        crate::session_log::log()
            .ok_or_else(unavailable)?
            .ensure_generation()
            .await?;
    }
    Ok(())
}

pub(crate) fn local_configured() -> bool {
    LOCAL.get().is_some()
}
pub(crate) fn local_ready() -> bool {
    LOCAL.get().is_some_and(|store| store.ready())
}
pub(crate) fn suspend_local() {
    if let Some(store) = LOCAL.get() {
        store.suspend();
    }
}

pub(crate) async fn reconcile(
    generation: Option<&str>,
    authorization_synced: bool,
) -> Result<(), Error> {
    if let Some(store) = LOCAL.get() {
        let Some(generation) = generation.filter(|g| valid_generation(g)) else {
            store.suspend();
            return Err(unavailable());
        };
        if !authorization_synced {
            store.suspend();
            return Err(unavailable());
        }
        store.reconcile(generation).await?;
    }
    Ok(())
}

pub(crate) fn applied(generation: Option<&str>) {
    if let (Some(store), Some(generation)) = (LOCAL.get(), generation) {
        store.applied(generation);
    }
}

pub(crate) fn local_session(
    state: &OwnerState,
    hash: &str,
) -> Option<Result<Option<Session>, Error>> {
    LOCAL.get().map(|store| store.lookup(state, hash, None))
}

pub(crate) fn configured() -> bool {
    LOCAL.get().is_some() || OWNER.get().is_some()
}

pub(crate) fn owner_configured() -> bool {
    OWNER.get().is_some()
}

pub(crate) fn mutation_authority(state: &OwnerState, user_id: &str) -> Option<String> {
    let region = state.session_authority(user_id)?;
    (LOCAL.get().is_some()
        || OWNER.get().is_some_and(|owner| owner.origins.contains_key(&region)))
        .then_some(region)
}

pub(crate) async fn pin_before_region_change(user_id: &str, current: &str) -> Result<(), Error> {
    if OWNER.get().is_some() {
        crate::state::owner().ok_or_else(unavailable)?
            .pin_session_authority(crate::session_log::log().ok_or_else(unavailable)?, user_id, current)
            .await?;
    }
    Ok(())
}

pub(crate) async fn change(
    state: &OwnerState,
    region: &str,
    user_id: &str,
    hash: &str,
    logout: bool,
) -> Result<(), Error> {
    let started = Instant::now();
    let result = if let Some(store) = LOCAL.get().filter(|store| store.region == region) {
        let generation = store.generation().ok_or_else(unavailable)?;
        store
            .change(state, &generation, user_id, hash, logout)
            .await
            .map(|_| ())
    } else {
        let owner = OWNER.get().ok_or_else(unavailable)?;
        let origin = owner.origins.get(region).ok_or_else(unavailable)?;
        let input = ChangeInput {
            generation: owner_generation().ok_or_else(unavailable)?,
            user_id: user_id.to_owned(),
            hash: hash.to_owned(),
            logout,
        };
        owner.change(origin, &input).await
    };
    crate::phase::REGIONAL_SESSION_CHANGE.since(started);
    result
}

/// Some means this mode is authoritative, including a missing or unavailable
/// token. Callers must not retry through an old in-memory copy or async importer.
pub(crate) async fn resolve(
    state: &OwnerState,
    hash: &str,
) -> Option<Result<Option<Session>, Error>> {
    if let Some(result) = local_session(state, hash) {
        return Some(result);
    }
    let owner = OWNER.get()?;
    let Some(generation) = owner_generation() else {
        return Some(Err(unavailable()));
    };
    owner.resolve_token(state, hash, &generation).await
}

impl Owner {
    async fn resolve_token(
        &self,
        state: &OwnerState,
        hash: &str,
        generation: &str,
    ) -> Option<Result<Option<Session>, Error>> {
        let known = state.session(hash);
        let authority = known.as_ref().and_then(|session| state.session_authority(&session.user_id));
        if authority
            .as_ref()
            .is_some_and(|region| !self.origins.contains_key(region))
        {
            return None;
        }
        Some(
            self.resolve(
                state,
                hash,
                authority.as_deref(),
                generation,
            )
            .await,
        )
    }
    async fn resolve(
        &self,
        state: &OwnerState,
        hash: &str,
        region: Option<&str>,
        generation: &str,
    ) -> Result<Option<Session>, Error> {
        let started = Instant::now();
        let _permit = tokio::time::timeout(TIMEOUT, self.permits.acquire())
            .await
            .map_err(|_| unavailable())?
            .map_err(|_| unavailable())?;
        let asks = self
            .origins
            .iter()
            .filter(|(r, _)| region.is_none_or(|wanted| wanted == r.as_str()))
            .map(|(region, origin)| async move {
                let answer = self.lookup(origin, hash, generation).await?;
                Ok::<_, Error>(answer.and_then(|answer| {
                    let user = state
                        .user(&answer.user_id)
                        .filter(|user| state.session_authority(&user.id).as_ref() == Some(region))?;
                    Some(Session {
                        region: user.region,
                        token: String::new(),
                        user_id: user.id,
                        token_hash: hash.to_owned(),
                        created_at: answer.created_at,
                    })
                }))
            });
        let result = async {
            use futures_util::StreamExt;
            let mut answers: futures_util::stream::FuturesUnordered<_> = asks.collect();
            let mut failed = false;
            while let Some(answer) = answers.next().await {
                match answer {
                    Ok(Some(session)) => return Ok(Some(session)),
                    Ok(None) => {}
                    Err(_) => failed = true,
                }
            }
            if failed { Err(unavailable()) } else { Ok(None) }
        }.await;
        crate::phase::REGIONAL_SESSION_CHECK.since(started);
        result
    }

    async fn lookup(
        &self,
        origin: &str,
        hash: &str,
        generation: &str,
    ) -> Result<Option<Answer>, Error> {
        let request = Request::builder()
            .uri(format!(
                "{origin}/_internal/session/authority?hash={hash}&generation={generation}"
            ))
            .header(TOKEN_HEADER, self.token.clone())
            .body(Body::empty())
            .map_err(|_| unavailable())?;
        tokio::time::timeout(TIMEOUT, async {
            let response = self
                .http
                .request(request)
                .await
                .map_err(|_| unavailable())?;
            match response.status() {
                StatusCode::NOT_FOUND => Ok(None),
                StatusCode::OK => {
                    let bytes = to_bytes(Body::new(response.into_body()), 4096)
                        .await
                        .map_err(|_| unavailable())?;
                    serde_json::from_slice(&bytes)
                        .map(Some)
                        .map_err(|_| unavailable())
                }
                _ => Err(unavailable()),
            }
        })
        .await
        .map_err(|_| unavailable())?
    }

    async fn change(&self, origin: &str, input: &ChangeInput) -> Result<(), Error> {
        let body = serde_json::to_vec(input).map_err(|_| unavailable())?;
        let request = Request::builder()
            .method("POST")
            .uri(format!("{origin}/_internal/session/authority"))
            .header(TOKEN_HEADER, self.token.clone())
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .map_err(|_| unavailable())?;
        tokio::time::timeout(TIMEOUT, async {
            let response = self
                .http
                .request(request)
                .await
                .map_err(|_| unavailable())?;
            let status = response.status();
            to_bytes(Body::new(response.into_body()), 4096)
                .await
                .map_err(|_| unavailable())?;
            match status {
                StatusCode::NO_CONTENT => Ok(()),
                StatusCode::UNAUTHORIZED => Err(invalid_session()),
                _ => Err(unavailable()),
            }
        })
        .await
        .map_err(|_| unavailable())?
    }
}

#[derive(Deserialize)]
pub(crate) struct Lookup {
    hash: String,
    generation: String,
}
#[derive(Serialize, Deserialize)]
pub(crate) struct ChangeInput {
    generation: String,
    user_id: String,
    hash: String,
    logout: bool,
}
#[derive(Serialize, Deserialize)]
struct Answer {
    user_id: String,
    created_at: DateTime<Utc>,
}

fn valid_generation(value: &str) -> bool {
    uuid::Uuid::parse_str(value).is_ok_and(|v| v.to_string() == value)
}
fn valid_hash(value: &str) -> bool {
    value.len() == 64 && value.bytes().all(|b| b.is_ascii_hexdigit())
}
fn authenticate(headers: &HeaderMap, expected: &HeaderValue) -> Result<(), Error> {
    if headers
        .get(TOKEN_HEADER)
        .is_some_and(|v| bool::from(v.as_bytes().ct_eq(expected.as_bytes())))
    {
        Ok(())
    } else {
        Err(new_api_error(StatusCode::FORBIDDEN, "forbidden"))
    }
}

struct AuthorityHttp {
    store: Arc<store::Store>,
    state: Arc<OwnerState>,
    token: HeaderValue,
}

fn authority_router(context: AuthorityHttp) -> axum::Router {
    axum::Router::new()
        .route(
            "/_internal/session/authority",
            axum::routing::get(lookup_handler).post(change_handler),
        )
        .with_state(Arc::new(context))
}

pub(crate) fn router() -> axum::Router {
    match (LOCAL.get(), crate::state::replication::raw_owner(), token()) {
        (Some(store), Some(state), Ok(token)) => authority_router(AuthorityHttp {
            store: Arc::clone(store),
            state: Arc::clone(state),
            token,
        }),
        _ => axum::Router::new(),
    }
}

async fn lookup_handler(
    State(context): State<Arc<AuthorityHttp>>,
    headers: HeaderMap,
    Query(query): Query<Lookup>,
) -> Result<Response, Error> {
    authenticate(&headers, &context.token)?;
    if !valid_hash(&query.hash) || !valid_generation(&query.generation) {
        return Err(new_api_error(
            StatusCode::BAD_REQUEST,
            "invalid_session_lookup",
        ));
    }
    match context
        .store
        .lookup(&context.state, &query.hash, Some(&query.generation))?
    {
        Some(session) => crate::response::json(
            StatusCode::OK,
            Answer {
                user_id: session.user_id,
                created_at: session.created_at,
            },
        ),
        None => Ok(StatusCode::NOT_FOUND.into_response()),
    }
}

async fn change_handler(
    State(context): State<Arc<AuthorityHttp>>,
    headers: HeaderMap,
    axum::Json(input): axum::Json<ChangeInput>,
) -> Result<Response, Error> {
    authenticate(&headers, &context.token)?;
    if !valid_hash(&input.hash) || !valid_generation(&input.generation) {
        return Err(new_api_error(
            StatusCode::BAD_REQUEST,
            "invalid_session_change",
        ));
    }
    context
        .store
        .change(
            &context.state,
            &input.generation,
            &input.user_id,
            &input.hash,
            input.logout,
        )
        .await?;
    Ok(StatusCode::NO_CONTENT.into_response())
}

#[derive(Clone)]
struct AuthorityResponse;
pub(crate) fn response(mut response: Response) -> Response {
    response.extensions_mut().insert(AuthorityResponse);
    response
}
pub(crate) fn is_response(response: &Response) -> bool {
    response.extensions().get::<AuthorityResponse>().is_some()
}

#[derive(Clone)]
struct OwnerSessionResponse;

// Only the durable owner login/logout handlers mark this response. No request
// header can reduce the acknowledgement scope.
pub(crate) fn owner_response(mut response: Response) -> Response {
    response.extensions_mut().insert(OwnerSessionResponse);
    response
}

pub(crate) fn is_owner_response(response: &Response) -> bool {
    response.extensions().get::<OwnerSessionResponse>().is_some()
}
