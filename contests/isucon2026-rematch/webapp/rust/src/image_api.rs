use std::sync::{Arc, LazyLock, OnceLock};

use axum::extract::{RawQuery, State};
use axum::http::{HeaderName, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use chrono::Utc;
use serde::Deserialize;
use subtle::ConstantTimeEq;

use crate::api_error::{Error, new_abuse_error, new_api_error};
use crate::bind::{Bind, Bindable, Binder, query_has_each_once};
use crate::context::HandlerContext;
use crate::image_cache;
use crate::image_signature::{
    canonical_exp, decode_signature, image_signature_for_verify_async, image_signing_key_bytes,
};
use crate::response::blob;

/// architect-cc 20：画像 GET の可否 SQL と本体の読み出しを専用のプールで行い、投稿・友達申請などの書き込みと
/// 地域のプールの取得を取り合わないようにする。#51036 の phase で image_auth_sql は平均177ms だが、PG 内の実行は
/// 2〜3ms で、asia2 の接続の大半は ClientRead（app 側の待ち）だった。`ISUREAL_IMAGE_DB_CONNS`（既定0）が正のときだけ
/// 作り、0 なら従来どおり地域のプールを使う。接続設定は地域のプールと同じ（同じ DB・statement cache）。
static IMAGE_DB: OnceLock<Option<sqlx::PgPool>> = OnceLock::new();

fn image_db(h: &HandlerContext) -> &sqlx::PgPool {
    IMAGE_DB
        .get_or_init(|| {
            let conns: u32 = std::env::var("ISUREAL_IMAGE_DB_CONNS")
                .ok()
                .and_then(|value| value.parse().ok())
                .unwrap_or(0);
            (conns > 0).then(|| {
                let pool = sqlx::postgres::PgPoolOptions::new()
                    .test_before_acquire(false)
                    .max_connections(conns)
                    .connect_lazy_with((*h.db.connect_options()).clone());
                crate::phase::register_pool("image".to_owned(), &pool);
                pool
            })
        })
        .as_ref()
        .unwrap_or(&h.db)
}

/// X5：画像本体を nginx の X-Accel-Redirect で返すか（既定1）。`ISUREAL_IMAGE_ACCEL=0` でアプリが本体を読んで返す
/// （asia1 の nginx を外した構成、または欧米の nginx から asia1 の地域別待受へ直接来る構成）。地域ごとの値は
/// `ISUREAL_IMAGE_ACCEL_<REGION>`（例 ISUREAL_IMAGE_ACCEL_EUROPE=0）が優先する
static ACCEL: LazyLock<(bool, std::collections::HashMap<String, bool>)> = LazyLock::new(|| {
    let flag = |value: Result<String, std::env::VarError>| value.as_deref() != Ok("0");
    let default = flag(std::env::var("ISUREAL_IMAGE_ACCEL"));
    let regions = ["asia", "europe", "america"]
        .into_iter()
        .filter_map(|region| {
            std::env::var(format!(
                "ISUREAL_IMAGE_ACCEL_{}",
                region.to_ascii_uppercase()
            ))
            .ok()
            .map(|value| (region.to_owned(), flag(Ok(value))))
        })
        .collect();
    (default, regions)
});

fn accel_enabled(region: &str) -> bool {
    ACCEL.1.get(region).copied().unwrap_or(ACCEL.0)
}

/// 期限を過ぎていれば 403（認可の後・本体を読んだ後のどちらでも同じ応答）
fn not_expired(exp: i64) -> Result<(), Error> {
    if exp <= Utc::now().timestamp() {
        return Err(new_api_error(StatusCode::FORBIDDEN, "image_forbidden"));
    }
    Ok(())
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct GetImageRequest {
    #[serde(skip)]
    pub image_id: String,
    #[serde(skip)]
    pub exp: String,
    #[serde(skip)]
    pub sig: String,
}

impl Bindable for GetImageRequest {
    fn bind(&mut self, b: &Binder) -> Result<(), String> {
        b.param("imageId", &mut self.image_id)?;
        b.query("exp", &mut self.exp)?;
        b.query("sig", &mut self.sig)
    }
}

pub async fn get_image_handler(
    State(h): State<Arc<HandlerContext>>,
    RawQuery(raw_query): RawQuery,
    input: Result<Bind<GetImageRequest>, Error>,
) -> Response {
    let _total = crate::phase::IMAGE_TOTAL.timer();
    let mut response = get_image(&h, raw_query.unwrap_or_default(), input)
        .await
        .into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

async fn get_image(
    h: &HandlerContext,
    raw_query: String,
    input: Result<Bind<GetImageRequest>, Error>,
) -> Result<Response, Error> {
    let Ok(Bind(input)) = input else {
        return Err(new_api_error(StatusCode::FORBIDDEN, "image_forbidden"));
    };
    // 検査は従来（parse_query・exp の to_string・sig の decode と再 encode）と同じで、確保しない
    if !query_has_each_once(&raw_query, "exp", "sig") {
        return Err(new_api_error(StatusCode::FORBIDDEN, "image_forbidden"));
    }
    let Some(exp) = canonical_exp(&input.exp).filter(|exp| *exp > Utc::now().timestamp()) else {
        return Err(new_api_error(StatusCode::FORBIDDEN, "image_forbidden"));
    };
    let Some(sig) = decode_signature(&input.sig) else {
        return Err(new_api_error(StatusCode::FORBIDDEN, "image_forbidden"));
    };

    // 署名鍵・種別・閲覧可否を1文で取る（画像本体は読まない）。判定内容は元の2文と同じ。
    #[derive(sqlx::FromRow)]
    struct ImageMeta {
        // Known on the SQL/auth-cache paths; current-post/profile fast paths
        // already validate their owner and only return its signing key.
        owner_user_id: Option<String>,
        secret_key_hash: String,
        media_type: String,
        visible: bool,
    }
    // 有効な期間の削除されていない投稿の画像なら、持ち主のメモリで決まる（ccarch-N6 段階2f。下の SQL の「投稿の画像」の条件と同じ）
    // アクティブな利用者の現在のプロフィール画像も、持ち主のメモリで決まる（SQL の「u.profile_image_id = i.id」）
    let owner = crate::state::owner();
    let cached = owner.and_then(|state| {
        state
            .visible_post_image(&input.image_id)
            .or_else(|| state.visible_profile_image(&input.image_id))
    });
    let meta: Option<ImageMeta> = match cached {
        Some(secret_key_hash) => Some(ImageMeta {
            owner_user_id: None,
            secret_key_hash,
            media_type: "image/jpeg".to_owned(),
            visible: true,
        }),
        None => {
            let (generation, cached) = owner
                .map(|state| state.image_authorization(&input.image_id))
                .unwrap_or((0, None));
            // architect-cc 11：全履歴の索引で「見える」と決まれば SQL を使わない（ISUREAL_IMAGE_INDEX=1 のときだけ）
            let cached = cached.or_else(|| owner.and_then(|state| state.indexed_image(&input.image_id)));
            if let Some(authorization) = cached {
                Some(ImageMeta {
                    owner_user_id: Some(authorization.owner_user_id),
                    secret_key_hash: authorization.secret_key_hash,
                    media_type: authorization.media_type,
                    visible: true,
                })
            } else {
                let sql_timer = crate::phase::IMAGE_AUTH_SQL.timer();
                let meta: Option<ImageMeta> = sqlx::query_as(
        r#"
   SELECT i.owner_user_id, u.secret_key_hash, i.media_type, COALESCE(
     u.profile_image_id = i.id
     OR EXISTS (
       SELECT 1 FROM posts p
       WHERE p.image_id = i.id AND p.author_id = u.id AND p.deleted_at IS NULL
     )
     OR EXISTS (
       SELECT 1 FROM realmojis r
       JOIN posts p ON p.id = r.post_id AND p.deleted_at IS NULL
       JOIN users author ON author.id = p.author_id AND author.status = 'active'
       WHERE r.image_id = i.id AND r.reactor_id = u.id AND r.replaced_at IS NULL AND r.deleted_at IS NULL
     ), false) AS visible
   FROM image_directory i JOIN users u ON u.id = i.owner_user_id
   WHERE i.id = $1 AND u.status = 'active'
  "#,
    )
    .bind(&input.image_id)
    .fetch_optional(image_db(h))
    .await?;
                drop(sql_timer);
                if let (Some(state), Some(meta)) = (owner, &meta)
                    && meta.visible
                    && let Some(owner_user_id) = &meta.owner_user_id
                {
                    state.remember_image_authorization(
                        generation,
                        &input.image_id,
                        crate::image_authorization::ImageAuthorization {
                            owner_user_id: owner_user_id.clone(),
                            secret_key_hash: meta.secret_key_hash.clone(),
                            media_type: meta.media_type.clone(),
                        },
                    );
                }
                meta
            }
        }
    };
    let Some(meta) = meta else {
        return Err(new_api_error(StatusCode::FORBIDDEN, "image_forbidden"));
    };
    let key = image_signing_key_bytes(&meta.secret_key_hash)?;
    let expected = image_signature_for_verify_async(&key, &input.image_id, exp).await;
    if !bool::from(sig.as_slice().ct_eq(expected.as_slice())) {
        return Err(new_abuse_error(
            StatusCode::FORBIDDEN,
            "image_forbidden",
            "invalid_signature",
        ));
    }

    // 削除・更新のコミット後に可否cacheを無効化する。即時反映は5秒以内の許容範囲に含まれる。
    if !meta.visible {
        return Err(new_api_error(StatusCode::FORBIDDEN, "image_forbidden"));
    }
    not_expired(exp)?;
    // X7（marie673・ichyo images.pack）：初期データの画像は1ファイル（images.pack）から pread で返す（個別ファイルの
    // open/stat/close と大きな directory の探索を使わない）。索引に無い ID は従来の経路へ
    if let Some(data) = crate::image_pack::read(&input.image_id).await {
        not_expired(exp)?;
        return crate::response::blob_bytes(StatusCode::OK, &meta.media_type, data);
    }
    // main 依頼（12:17、runs/analysis/main-request-recent-app.md）：nocopy で imgcache に書かなかった新しい本体は、受けたときの
    // Bytes をアプリ内の LRU から返す（blob サービスへの HTTP 往復なし、imgcache にも書かない）。LRU に有る本体は imgcache には
    // 無い（複製を省いたものだけ入れる）ので、派生キャッシュの確認（metadata の syscall）より先に引いても結果は同じ。
    // 初期データと複製ありの本体は LRU に無く、従来どおり派生キャッシュ（X-Accel または X5 の直接）へ
    if image_cache::recent_enabled() {
        if let Some(data) = image_cache::recent(&input.image_id) {
            crate::phase::IMAGE_RECENT_HIT.record(std::time::Duration::ZERO);
            not_expired(exp)?;
            return crate::response::blob_bytes(StatusCode::OK, &meta.media_type, data);
        }
        crate::phase::IMAGE_RECENT_MISS.record(std::time::Duration::ZERO);
    }
    if accel_enabled(&h.config.region) {
        if let Some(uri) = image_cache::accel_uri(&input.image_id).await {
            return Ok((
                StatusCode::OK,
                [
                    (header::CONTENT_TYPE, meta.media_type),
                    (HeaderName::from_static("x-accel-redirect"), uri),
                ],
            )
                .into_response());
        }
    } else if let Some(data) = image_cache::read(&input.image_id).await {
        // X5：前段に nginx が無い（ISUREAL_IMAGE_ACCEL=0）ので、派生キャッシュの本体をアプリが読んで返す
        not_expired(exp)?;
        return blob(StatusCode::OK, &meta.media_type, data);
    }
    // ISUREAL_IMAGE_CACHE_EXTERNAL=0：blob サービスの本体（走行中のアップロード）は SQL を引かず blob から読んで返し、
    // 派生キャッシュには書かない（asia1 のディスク書き込みを半分にする）。無い ID（初期データ）は従来の SQL へ
    // この走行で blob にだけ置いた ID（LRU から溢れたもの）だけ blob を引く。imgcache に無い初期画像は blob に無いので
    // 404 の1往復を省いて PG へ（#51377 で 3,948 回）。再起動後は集合が空なので PG の行（blob_external）経由で同じ本体を読む
    if !image_cache::caches_external()
        && image_cache::uploaded_externally(&input.image_id)
        && let Some(data) = crate::image_blob::fetch_external(&input.image_id).await
    {
        let data = bytes::Bytes::from(data);
        if image_cache::external_reads_to_memory() {
            image_cache::remember_external_read(&input.image_id, &data);
        }
        not_expired(exp)?;
        return crate::response::blob_bytes(StatusCode::OK, &meta.media_type, data);
    }
    // 未キャッシュなら DB から読み、次回からは nginx が返せるように書いておく
    let data = crate::image_blob::load(image_db(h), &input.image_id).await?;
    let Some(loaded) = data else {
        return Err(new_api_error(StatusCode::FORBIDDEN, "image_forbidden"));
    };
    let data = bytes::Bytes::from(loaded.data);
    if loaded.external && image_cache::external_reads_to_memory() {
        image_cache::remember_external_read(&input.image_id, &data);
    } else {
        image_cache::write(&input.image_id, &data).await;
    }
    not_expired(exp)?;
    crate::response::blob_bytes(StatusCode::OK, &meta.media_type, data)
}

#[cfg(test)]
mod tests;
