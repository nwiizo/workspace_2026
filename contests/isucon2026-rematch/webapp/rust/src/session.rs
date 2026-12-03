use std::sync::Arc;

use anyhow::Context as _;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::middleware::Next;
use axum::response::Response;
use sha2::{Digest, Sha256};
use sqlx::{PgConnection, PgPool};
use uuid::Uuid;

use crate::api_error::{Error, new_api_error};
use crate::context::HandlerContext;
use crate::logger;
pub use crate::session_record::Session;

pub fn get_session(req: &Request) -> Option<&Session> {
    req.extensions().get::<Session>()
}

/// I3：asia1（状態の持ち主）が中継先（asia2 の Memories）へ渡す、検証済みのセッション。
/// asia1 がメモリで検証してから署名し、asia2 は PG の login_sessions を引かずにこれを使う
/// （ログインのセッションは asia1 の追記ログにあり、PG には無い）。
pub const RELAY_SESSION_HEADER: &str = "x-isureal-session";
/// 署名の有効期間（中継の往復だけを許す。時計は 4 台とも chrony で合っている）
const RELAY_SESSION_TTL_SECS: i64 = 60;

static RELAY_KEY: std::sync::LazyLock<Option<Vec<u8>>> = std::sync::LazyLock::new(|| {
    std::env::var("ISUREAL_BLOB_KEY")
        .ok()
        .filter(|key| key.len() >= 16)
        .map(String::into_bytes)
});

pub fn relay_key() -> Option<&'static [u8]> {
    RELAY_KEY.as_deref()
}

fn relay_mac(key: &[u8], payload: &str) -> hmac::Hmac<Sha256> {
    use hmac::Mac;
    let mut mac = hmac::Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts keys of any size");
    mac.update(payload.as_bytes());
    mac
}

fn sign_relay_session_at(key: &[u8], session: &Session, issued_at: i64) -> String {
    use hmac::Mac;
    let payload = format!(
        "{issued_at}|{}|{}|{}|{}",
        session.user_id,
        session.region,
        session.created_at.timestamp_micros(),
        session.token_hash
    );
    let signature = hex::encode(relay_mac(key, &payload).finalize().into_bytes());
    format!("{payload}|{signature}")
}

fn verify_relay_session_at(key: &[u8], value: &str, now: i64) -> Option<Session> {
    use hmac::Mac;
    let (payload, signature) = value.rsplit_once('|')?;
    relay_mac(key, payload)
        .verify_slice(&hex::decode(signature).ok()?)
        .ok()?;
    let mut fields = payload.split('|');
    let issued_at: i64 = fields.next()?.parse().ok()?;
    if (now - issued_at).abs() > RELAY_SESSION_TTL_SECS {
        return None;
    }
    let user_id = fields.next()?.to_owned();
    let region = fields.next()?.to_owned();
    let created_at = chrono::DateTime::from_timestamp_micros(fields.next()?.parse().ok()?)?;
    let token_hash = fields.next()?.to_owned();
    if fields.next().is_some() {
        return None;
    }
    Some(Session {
        region,
        token: String::new(),
        user_id,
        token_hash,
        created_at,
    })
}

/// 中継の前（asia1）：利用者の要求に付いた同名のヘッダーは必ず外し、Authorization を状態の持ち主のメモリで検証する。
/// 有効なら署名したヘッダーを付ける。無効なトークンは asia2 へ送らずにここで 401（asia2 の session_middleware と
/// 同じ応答）。Authorization が無い・形式が違う・持ち主が無効なときは従来どおりそのまま中継し、asia2 が判定する。
/// main（E445 の欧米の Memories 401）：判定は session_middleware の持ち主の経路と同じ（未着の token を待ち、地域の複製へ
/// 問い合わせて取り込む）。従来はメモリに無ければ即 401 で、15b の手元ログイン直後に走行中の作者として asia1 へ中継された
/// Memories が、持ち主への届けより先に着くと 401 になった（走行後の確認で出れば FAIL、E442）。
/// 検証できたセッションを返す（Authorization が無い・持ち主が無効なら None）。P2 の前段が pack で答えるかの判定に使う
pub async fn prepare_relay(req: &mut Request) -> Result<Option<Session>, Error> {
    req.headers_mut().remove(RELAY_SESSION_HEADER);
    let (Some(state), Some(key)) = (crate::state::owner(), relay_key()) else {
        return Ok(None);
    };
    let Some(token) = req
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
    else {
        return Ok(None);
    };
    let token_hash = hex::encode(Sha256::digest(token.as_bytes()));
    let session = owner_session(state, &token_hash)
        .await?
        .ok_or_else(|| new_api_error(StatusCode::UNAUTHORIZED, "invalid_session"))?;
    let value = sign_relay_session_at(key, &session, chrono::Utc::now().timestamp());
    if let Ok(value) = axum::http::HeaderValue::from_str(&value) {
        req.headers_mut().insert(RELAY_SESSION_HEADER, value);
    }
    Ok(Some(session))
}

/// A1：asia1 の前段が検証して署名した中継の要求か（asia2 の複製は振り分けずにそのまま手元で処理する。持ち主へ戻すと
/// asia1 の前段がまた asia2 へ中継して輪になる）
pub(crate) fn owner_relayed(headers: &HeaderMap) -> bool {
    relayed_session(headers).is_some()
}

/// 中継先（asia2）：asia1 が署名したセッションがあれば、それを使う（署名・期限が合わなければ無視して従来の検証）
fn relayed_session(headers: &HeaderMap) -> Option<Session> {
    // A1：持ち主のプロセス（asia1）だけは使わない。asia2 が複製になって状態が有効でも、asia1 が検証した中継は受ける
    if crate::config::state_owner_wanted() {
        return None;
    }
    let key = relay_key()?;
    let value = headers.get(RELAY_SESSION_HEADER)?.to_str().ok()?;
    let session = verify_relay_session_at(key, value, chrono::Utc::now().timestamp())?;
    // 中継されたトークンと署名したセッションが同じものであることも確かめる
    let token = headers
        .get(header::AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")?;
    (hex::encode(Sha256::digest(token.as_bytes())) == session.token_hash).then_some(session)
}

/// 延長戦 15b：未着の token を待つ上限（未設定・0 なら待たない）
static UNKNOWN_SESSION_WAIT: std::sync::LazyLock<Option<std::time::Duration>> =
    std::sync::LazyLock::new(|| {
        std::env::var("ISUREAL_SESSION_UNKNOWN_WAIT_MS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .filter(|ms| *ms > 0)
            .map(std::time::Duration::from_millis)
    });

/// 持ち主のメモリでの判定（session_middleware と中継の署名の共通）
async fn owner_session(
    state: &crate::state::OwnerState,
    token_hash: &str,
) -> Result<Option<Session>, Error> {
    if let Some(result) = crate::regional_session::resolve(state, token_hash).await {
        return result;
    }
    // 延長戦 15b：欧米の複製がログインを手元で受け、持ち主へは後から届ける構成（ISUREAL_SESSION_UNKNOWN_WAIT_MS）では、
    // 持ち主に未着の token を少し待ってから判定する（marie673 の「未知の token を少し待つ」）。複製（欧米）でも同じ
    let session = state.session(token_hash);
    if session.is_some() {
        return Ok(session);
    }
    if let Some(cap) = *UNKNOWN_SESSION_WAIT {
        let deadline = std::time::Instant::now() + cap;
        while std::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            if let Some(session) = state.session(token_hash) {
                return Ok(Some(session));
            }
        }
    }
    // 15b の修正（main）：地域の複製が手元で発行したセッションなら、持ち主の追記ログに取り込んでから通す
    // main（E448）：取り込みは地域の複製の適用を待たない（待つと中継の Memories が 1.9 秒かかって 401 の一因になった）。
    // 届けの列が先に当てていた・古いログインとして捨てた場合も、いまのメモリで判定する
    if let (Some((user_id, created_at)), Some(log)) = (
        crate::replica::session_lookup::lookup_unknown_session(token_hash).await,
        crate::session_log::log(),
    ) {
        if state
            .import_login(log, &user_id, token_hash, created_at)
            .await?
        {
            crate::phase::SESSION_LOOKUP_IMPORT.since(std::time::Instant::now());
        }
        return Ok(state.session(token_hash));
    }
    Ok(None)
}

async fn get_session_from_header(
    headers: &HeaderMap,
    db: &PgPool,
) -> Result<Option<Session>, Error> {
    let auth_header = headers
        .get(header::AUTHORIZATION)
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
        .unwrap_or_default();
    if auth_header.is_empty() {
        return Ok(None);
    }
    let Some(token) = auth_header.strip_prefix("Bearer ") else {
        logger::warn("Invalid authorization header format(not started with Bearer)");
        return Err(new_api_error(StatusCode::UNAUTHORIZED, "invalid_session"));
    };

    let token_hash = hex::encode(Sha256::digest(token.as_bytes()));
    // I3：asia1 が検証して署名したセッション（Memories の中継）。A1：asia2 の複製では写しより先に見る（新しいログインが
    // 写しに未着でも asia1 の検証を使う）
    if let Some(session) = relayed_session(headers) {
        return Ok(Some(session));
    }
    // 状態の持ち主が有効ならメモリから（ccarch-N6。判定は下の SQL と同じ）
    if let Some(state) = crate::state::owner() {
        return owner_session(state, &token_hash).await;
    }
    let session: Option<Session> = sqlx::query_as(
        r#"
		SELECT s.user_id, s.token_hash, s.created_at, u.region
		FROM login_sessions s JOIN users u ON u.id = s.user_id
		WHERE s.token_hash = $1
		  AND s.active = true AND u.status = 'active'
	"#,
    )
    .bind(&token_hash)
    .fetch_optional(db)
    .await
    .context("failed to get session")?;
    Ok(session)
}

pub async fn session_middleware(
    State((handler_context, auth_required)): State<(Arc<HandlerContext>, bool)>,
    mut req: Request,
    next: Next,
) -> Result<Response, Error> {
    crate::replica::request_stage("session");
    let session = get_session_from_header(req.headers(), &handler_context.db).await?;
    if session.is_none() && auth_required {
        crate::request_drain::drain_rejected_request(req);
        return Err(new_api_error(StatusCode::UNAUTHORIZED, "invalid_session"));
    }
    if let Some(session) = &session {
        req.extensions_mut().insert(session.clone());
    }
    let mut response = next.run(req).await;
    if let Some(session) = session {
        response.extensions_mut().insert(session);
    }
    Ok(response)
}

pub async fn invalidate_login_session(
    db: &PgPool,
    user_id: &str,
    token_hash: &str,
) -> Result<(), Error> {
    let mut tx = db.begin().await.context("failed to begin transaction")?;

    let _locked_user_id: String =
        sqlx::query_scalar("SELECT id FROM users WHERE id = $1 FOR NO KEY UPDATE")
            .bind(user_id)
            .fetch_one(&mut *tx)
            .await
            .context("failed to lock user")?;

    sqlx::query(
        r#"
		UPDATE login_sessions
		SET active = false, invalidated_at = clock_timestamp(), reason = 'logout'
		WHERE user_id = $1 AND active = true AND token_hash = $2
	"#,
    )
    .bind(user_id)
    .bind(token_hash)
    .execute(&mut *tx)
    .await
    .context("failed to invalidate sessions")?;

    tx.commit().await.context("failed to commit transaction")?;

    Ok(())
}

// 2026-09-03: リファクタリング後にこの関数の利用がないようです。消すのはいかがでしょうか
pub async fn create_login_session(db: &PgPool, user_id: &str) -> Result<Session, Error> {
    let mut tx = db.begin().await.context("failed to begin transaction")?;
    let session = create_login_session_tx(&mut tx, user_id).await?;
    tx.commit().await.context("failed to commit transaction")?;
    Ok(session)
}

pub async fn create_login_session_tx(
    tx: &mut PgConnection,
    user_id: &str,
) -> Result<Session, Error> {
    let random_token = Uuid::new_v4().to_string();
    let token_hash = hex::encode(Sha256::digest(random_token.as_bytes()));
    let _locked_user_id: String = sqlx::query_scalar(
        "SELECT id FROM users WHERE id = $1 AND status = 'active' FOR NO KEY UPDATE",
    )
    .bind(user_id)
    .fetch_one(&mut *tx)
    .await
    .context("failed to lock user")?;
    sqlx::query(
        r#"
  UPDATE login_sessions
  SET active = false, invalidated_at = clock_timestamp(), reason = 'replaced'
  WHERE user_id = $1 AND active = true
 "#,
    )
    .bind(user_id)
    .execute(&mut *tx)
    .await
    .context("failed to invalidate sessions")?;
    let session_id = Uuid::new_v4().to_string();
    // 書いた行を RETURNING で受け取る（元：INSERT の後に get_login_session で読み直し。利用者の行ロックを持つ間の
    // 往復を1つ減らす：refactor-R16。列は読み直しと同じ user_id・token_hash・created_at）
    let mut session: Session = sqlx::query_as(
        r#"
  INSERT INTO login_sessions (id, user_id, token_hash)
  VALUES ($1, $2, $3)
  RETURNING user_id, token_hash, created_at
 "#,
    )
    .bind(&session_id)
    .bind(user_id)
    .bind(&token_hash)
    .fetch_one(&mut *tx)
    .await
    .context("failed to insert session")?;
    session.token = random_token;
    Ok(session)
}

#[cfg(test)]
mod relay_tests {
    use super::*;

    fn session() -> Session {
        Session {
            region: "europe".to_owned(),
            token: String::new(),
            user_id: "11111111-2222-3333-4444-555555555555".to_owned(),
            token_hash: hex::encode(Sha256::digest(b"token")),
            created_at: chrono::DateTime::from_timestamp_micros(1_794_000_000_123_456).unwrap(),
        }
    }

    #[test]
    fn relay_session_round_trip_and_rejections() {
        let key = b"0123456789abcdef0123456789abcdef";
        let value = sign_relay_session_at(key, &session(), 1_000);
        let verified = verify_relay_session_at(key, &value, 1_010).expect("valid");
        assert_eq!(verified.user_id, session().user_id);
        assert_eq!(verified.region, "europe");
        assert_eq!(verified.token_hash, session().token_hash);
        assert_eq!(verified.created_at, session().created_at);
        // 期限切れ・別の鍵・改ざんは使わない
        assert!(verify_relay_session_at(key, &value, 1_000 + RELAY_SESSION_TTL_SECS + 1).is_none());
        assert!(verify_relay_session_at(b"another-key-another-key-another!", &value, 1_010).is_none());
        let tampered = value.replacen("europe", "asia", 1);
        assert!(verify_relay_session_at(key, &tampered, 1_010).is_none());
        assert!(verify_relay_session_at(key, "garbage", 1_010).is_none());
    }
}
