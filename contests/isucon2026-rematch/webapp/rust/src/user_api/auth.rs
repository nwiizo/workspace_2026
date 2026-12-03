//! 登録・ログイン・ログアウト：セッションの発行と取り消し（地域のセッションの記録・持ち主への取り込みを含む）
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::*;
use crate::action_log::Username;
use crate::response::no_content;
use crate::session::invalidate_login_session;
use crate::user::USERNAME_PATTERN;

fn login_response(token: String, user: &User) -> Result<Response, Error> {
    // E578 asia1: 27,692件、平均246B・最大314B。to_vecの128Bからの再確保を省く。
    crate::response::json_with_capacity(
        StatusCode::OK,
        LoginResponse {
            token,
            user: new_session_user_response(user),
        },
        384,
    )
}

pub async fn register_handler(
    State(h): State<Arc<HandlerContext>>,
    username: Username,
    Bind(input): Bind<RegisterRequest>,
) -> Result<Response, Error> {
    username.set(&input.username);
    if !USERNAME_PATTERN.is_match(&input.username)
        || !valid_user_text(&input.display_name, 1, 100)
        || !valid_region(&input.region)
    {
        return Err(new_api_error(
            StatusCode::BAD_REQUEST,
            "invalid_registration",
        ));
    }
    let secret_key = Uuid::new_v4().to_string();
    let hash = Sha256::digest(secret_key.as_bytes());
    let mut tx = h.db.begin().await?;
    // ユーザー名の一意性は一意インデックス（users_username_key）で保証する。
    // 登録先の地域の対象が変わるので、その地域の開始とだけ待ち合わせる（共有ロック）。
    let lock_started = std::time::Instant::now();
    crate::admin_posting_window_api::lock_region_members(&mut tx, &[input.region.as_str()]).await?;
    let lock_wait = lock_started.elapsed();
    // E518（E513 の asia1：登録 1,978 件・平均 0.92 秒、europe1 0.30 秒）：重複は INSERT の一意制約の違反（23505）で
    // 409 にする（下の map_err。EXISTS の確認と同じ条件 username = $1 の一意インデックス）。asia2 への往復を 1 つ減らす
    let user_id = Uuid::new_v4().to_string();
    // 書いた行を RETURNING で受け取る（元：INSERT の後に get_user で読み直し。開始と待ち合わせる地域の共有ロックを
    // 持つ間の往復を1つ減らす：refactor-R15。新しい利用者の status は既定の active なので get_user の条件も満たす）
    let mut user: User = sqlx::query_as(&format!(
        "INSERT INTO users (id, username, secret_key_hash, display_name, region) VALUES ($1, $2, $3, $4, $5) RETURNING {}",
        USER_COLUMNS.join(", ")
    ))
    .bind(&user_id)
    .bind(&input.username)
    .bind(hex::encode(hash))
    .bind(&input.display_name)
    .bind(&input.region)
    .fetch_one(&mut *tx)
    .await
    .map_err(|err| match err.as_database_error().and_then(|db| db.code()) {
        Some(code) if code == "23505" => new_api_error(StatusCode::CONFLICT, "username_taken"),
        _ => Error::from(err),
    })?;
    user.set_image_key()?;
    tx.commit().await?;
    // 地域の開始（排他）を待たせた共有ロックの保持が長い登録だけ残す
    let hold = lock_started.elapsed().saturating_sub(lock_wait);
    if hold.as_millis() >= 100 {
        crate::logger::info(&format!(
            "register_lock_hold region={} wait_ms={} hold_ms={}",
            input.region,
            lock_wait.as_millis(),
            hold.as_millis()
        ));
    }
    // E518：持ち主のメモリへは書いた行をそのまま当てる（読み直しの SELECT を省く）
    match crate::state::owner() {
        Some(state) => state.record_registered_user(user.clone()).await,
        None => crate::state::sync::after_user_write(&user_id).await,
    }
    json(
        StatusCode::CREATED,
        RegisterResponse {
            secret_key,
            user: new_session_user_response(&user),
        },
    )
}

pub async fn login_handler(
    State(h): State<Arc<HandlerContext>>,
    username: Username,
    Bind(input): Bind<LoginRequest>,
) -> Result<Response, Error> {
    let _total = crate::phase::LOGIN_TOTAL.timer();
    username.set(&input.username);
    if !USERNAME_PATTERN.is_match(&input.username) {
        return Err(new_api_error(
            StatusCode::UNAUTHORIZED,
            "invalid_credentials",
        ));
    }
    // 照合はロックなしで行い、合ったときだけ利用者の行をロックしてセッションを作る（E24）。
    // 総当たりの失敗ログインが本人の行ロック（投稿など）と競合しないようにする。
    // 状態の持ち主が有効なら照合はメモリで行う（ccarch-N6。退会済みも含めて同じ行を引く）
    let user: Option<User> = match crate::state::owner() {
        Some(state) => state.user_by_username(&input.username),
        None => sqlx::query_as("SELECT id, username, secret_key_hash, display_name, bio, profile_image_id, region, account_type, status FROM users WHERE username = $1")
            .bind(&input.username)
            .fetch_optional(&h.db)
            .await?,
    };
    let Some(user) = user else {
        return Err(new_api_error(
            StatusCode::UNAUTHORIZED,
            "invalid_credentials",
        ));
    };
    let hash = Sha256::digest(input.secret_key.as_bytes());
    if user.status != "active" || user.secret_key_hash != hex::encode(hash) {
        return Err(new_api_error(
            StatusCode::UNAUTHORIZED,
            "invalid_credentials",
        ));
    }
    // セッション作成（行ロック→古いセッションの無効化→挿入）を DB の関数1回・1往復の自動コミットで行う（S04-cc）。
    // status='active' の行をロックする。照合後に退会していれば not_found → 401
    let random_token = Uuid::new_v4().to_string();
    let token_hash = hex::encode(Sha256::digest(random_token.as_bytes()));
    if crate::regional_session::configured() {
        let state = crate::state::owner().ok_or_else(||
            new_api_error(StatusCode::SERVICE_UNAVAILABLE, "session_authority_unavailable"))?;
        if let Some(authority) = crate::regional_session::mutation_authority(state, &user.id) {
            crate::regional_session::change(state, &authority, &user.id, &token_hash, false).await?;
            return Ok(crate::regional_session::response(login_response(
                random_token,
                &user,
            )?));
        }
    }
    // 延長戦 15b：欧米の履歴の複製は、ログインを手元の写しに当てて即座に返し、持ち主（asia1 の追記ログ）へは列で届ける
    if crate::replica::local_sessions()
        && let Some(state) = crate::state::owner()
    {
        let created_at = chrono::DateTime::from_timestamp_micros(chrono::Utc::now().timestamp_micros())
            .ok_or_else(|| anyhow::anyhow!("invalid timestamp"))?;
        state.mirror_local_session(crate::session_log::Record::Login {
            user_id: user.id.clone(),
            token_hash: token_hash.clone(),
            created_at,
        });
        crate::replica::import_session(false, &user.id, &token_hash);
        return login_response(random_token, &user);
    }
    // I3：状態の持ち主とセッションのログが有効なら、PG ではなく asia1 のログに書き、確定してから応答する
    if let (Some(state), Some(log)) = (crate::state::owner(), crate::session_log::log()) {
        if state
            .login_with_log(log, &user.id, &token_hash)
            .await?
            .is_none()
        {
            return Err(new_api_error(
                StatusCode::UNAUTHORIZED,
                "invalid_credentials",
            ));
        }
        let response = login_response(random_token, &user)?;
        return Ok(if crate::regional_session::owner_configured() {
            crate::regional_session::owner_response(response)
        } else {
            response
        });
    }
    let row: (
        String,
        Option<String>,
        Option<String>,
        Option<chrono::DateTime<chrono::Utc>>,
    ) = sqlx::query_as("SELECT * FROM isureal_create_login_session($1, $2, $3)")
        .bind(&user.id)
        .bind(Uuid::new_v4().to_string())
        .bind(&token_hash)
        .fetch_one(&h.db)
        .await?;
    let (code, _, _, created_at) = row;
    let Some(created_at) = created_at.filter(|_| code == "ok") else {
        return Err(new_api_error(
            StatusCode::UNAUTHORIZED,
            "invalid_credentials",
        ));
    };
    let session = Session {
        region: String::new(),
        token: random_token,
        user_id: user.id.clone(),
        token_hash,
        created_at,
    };
    // 遅れたcallbackが失効済みtokenを戻さないよう、現在の有効なセッションを反映する。
    match crate::state::owner() {
        Some(state) => {
            state
                .record_login_session(&user.id, &session.token_hash, session.created_at)
                .await
        }
        None => crate::state::sync::after_session_write(&user.id).await,
    }
    login_response(session.token, &user)
}

pub async fn logout_handler(
    State(h): State<Arc<HandlerContext>>,
    session: Option<Extension<Session>>,
) -> Result<Response, Error> {
    let Some(Extension(session)) = session else {
        return Err(new_api_error(StatusCode::UNAUTHORIZED, "invalid_session"));
    };
    if crate::regional_session::configured() {
        let state = crate::state::owner().ok_or_else(||
            new_api_error(StatusCode::SERVICE_UNAVAILABLE, "session_authority_unavailable"))?;
        if let Some(authority) = crate::regional_session::mutation_authority(state, &session.user_id) {
            crate::regional_session::change(state, &authority, &session.user_id, &session.token_hash, true).await?;
            return Ok(crate::regional_session::response(no_content(StatusCode::NO_CONTENT)?));
        }
    }
    // 延長戦 15b：欧米の履歴の複製は、ログアウトを手元の写しに当てて即座に返し、持ち主へは列で届ける（ログインの後ろに並ぶ）
    if crate::replica::local_sessions()
        && let Some(state) = crate::state::owner()
    {
        state.mirror_local_session(crate::session_log::Record::Logout {
            user_id: session.user_id.clone(),
            token_hash: session.token_hash.clone(),
        });
        crate::replica::import_session(true, &session.user_id, &session.token_hash);
        return no_content(StatusCode::NO_CONTENT);
    }
    if let (Some(state), Some(log)) = (crate::state::owner(), crate::session_log::log()) {
        state
            .logout_with_log(log, &session.user_id, &session.token_hash)
            .await?;
        let response = no_content(StatusCode::NO_CONTENT)?;
        return Ok(if crate::regional_session::owner_configured() {
            crate::regional_session::owner_response(response)
        } else {
            response
        });
    }
    invalidate_login_session(&h.db, &session.user_id, &session.token_hash).await?;
    crate::state::sync::after_session_write(&session.user_id).await;
    no_content(StatusCode::NO_CONTENT)
}
