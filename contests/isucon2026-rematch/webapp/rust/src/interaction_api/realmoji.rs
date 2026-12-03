use super::*;
use std::sync::Arc;

use axum::Extension;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::Response;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::api_error::{Error, new_api_error};
use crate::bind::{Bind, Bindable, Binder, FileHeader};
use crate::context::HandlerContext;
use crate::db::args;
use crate::jpeg;
use crate::post::{get_post_fast, post_permissions_on_pool};
use crate::realmoji::{RealMoji, select_current_real_mojis};
use crate::response::{json, no_content};
use crate::session::Session;
use crate::user::User;

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct ReplaceRealMojiRequest {
    #[serde(skip)]
    pub post_id: String,
    #[serde(skip)]
    pub image: Option<FileHeader>,
    #[serde(skip)]
    pub reaction_type: String,
}

impl Bindable for ReplaceRealMojiRequest {
    fn bind(&mut self, b: &Binder) -> Result<(), String> {
        b.param("postId", &mut self.post_id)?;
        b.form_file("image", &mut self.image)?;
        b.form("reactionType", &mut self.reaction_type)
    }
}

mod response;
pub use response::{ReplaceRealMojiResponse, new_real_moji_response};

pub async fn replace_real_moji_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    Bind(input): Bind<ReplaceRealMojiRequest>,
) -> Result<Response, Error> {
    let Some(image) = &input.image else {
        return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_realmoji"));
    };
    match input.reaction_type.as_str() {
        "like" | "smile" | "surprise" | "heart" | "laugh" | "instant" => {}
        _ => return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_realmoji")),
    }
    let data = image.open();
    // X6'：署名の材料（作者の鍵・画像 ID・exp）を送り先に渡し、検証と同時に署名も計算してもらう。鍵は持ち主のメモリから
    // だけ引く（DB は引かない。持ち主でないプロセスや試験では頼まず、従来どおり応答時に計算する。pg18 の verify-x6 の指摘）
    let image_id = crate::row_id::new_row_id();
    let sign = crate::state::owner()
        .and_then(|state| state.user(&session.user_id))
        .and_then(|user| crate::image_signature::image_signing_key(&user.secret_key_hash).ok())
        .map(|key| jpeg::SignRequest {
            key,
            image_id: image_id.clone(),
            exp: crate::image_signature::image_exp_at(chrono::Utc::now().timestamp()),
        });
    let img = match jpeg::decode_signing(data.clone(), sign).await {
        Ok(img) => img,
        Err(_) => return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_realmoji")),
    };
    if img.width > 512 || img.height > 512 {
        return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_realmoji"));
    }

    let actor = &session.user_id;
    let post = match get_post_fast(&h.db, &input.post_id).await {
        Err(err) if err.is_no_rows() => {
            return Err(new_api_error(
                StatusCode::FORBIDDEN,
                "interaction_forbidden",
            ));
        }
        result => result?,
    };
    if *actor == post.author_id {
        return Err(new_api_error(
            StatusCode::FORBIDDEN,
            "interaction_forbidden",
        ));
    }
    // 画像本体は、2人の利用者の行ロックを取る前に別に書く（投稿の E31 と同じ）。行ロックを持ったまま本体を書くと、
    // 人気の投稿者への反応・友達申請・コメントがその行で本体の書き込みの分だけ待つ（research R3：4日目に5〜6秒）。
    // 本体だけでは閲覧できない（可否は RealMoji の行で決まる）ので、失敗したら参照の無い本体を消す。
    // A7：新規の本体は外部の耐久ファイルへ（有効なとき）。2人の行ロックの前に別に書く
    crate::image_blob::insert_standalone(&h.db, &h.config.region, &image_id, actor, data.clone()).await?;
    // 延長戦 F2：判定と書き込みを DB の関数 1 回（自動コミット）で行う（isureal_replace_realmoji、friend-request の S03-cc と同じ形）。
    // 従来は BEGIN→2 人の行ロック→閲覧可否→UPDATE→INSERT→get_user→COMMIT の約 8 往復で、その間ずっとロックと接続を持っていた
    // （#51158 で平均 0.604s、INSERT 自体は 2.5ms）。ロックの種類・順序と判定は関数の中で同じ
    let committed =
        replace_with_function(crate::post_api::general_write_db(&h.db), actor, &post.id, &image_id, &input.reaction_type).await;
    let (reaction, user) = match committed {
        Ok(values) => values,
        Err(err) => {
            let _ = sqlx::query(
                "DELETE FROM image_objects WHERE id = $1 AND NOT EXISTS (SELECT 1 FROM realmojis WHERE image_id = $1)",
            )
            .bind(&image_id)
            .execute(&h.db)
            .await;
            return Err(err);
        }
    };
    // 書いた行でメモリを更新する（同じ投稿の一覧の DB の読み直しを投稿ごとのロックの下で順に待たない、ccarch-N18）
    crate::state::sync::after_realmoji_created(&reaction).await;
    crate::image_cache::write_uploaded(&image_id, &data, image.retained_bytes()).await;
    json(
        StatusCode::CREATED,
        new_real_moji_response(&reaction, &user),
    )
}

/// isureal_replace_realmoji の戻り行（code：ok / not_found / forbidden）
#[derive(sqlx::FromRow)]
struct ReplaceRealMojiCall {
    o_code: String,
    o_id: Option<String>,
    o_post_id: Option<String>,
    o_reactor_id: Option<String>,
    o_image_id: Option<String>,
    o_reaction_type: Option<String>,
    o_created_at: Option<DateTime<Utc>>,
    o_replaced_at: Option<DateTime<Utc>>,
    o_deleted_at: Option<DateTime<Utc>>,
}

async fn replace_with_function(
    db: &sqlx::PgPool,
    actor: &str,
    post_id: &str,
    image_id: &str,
    reaction_type: &str,
) -> Result<(RealMoji, User), Error> {
    let row: ReplaceRealMojiCall =
        sqlx::query_as("SELECT * FROM isureal_replace_realmoji($1, $2, $3, $4, $5)")
            .bind(actor)
            .bind(post_id)
            .bind(crate::row_id::new_row_id())
            .bind(image_id)
            .bind(reaction_type)
            .fetch_one(db)
            .await?;
    check_call(&row.o_code, "relationship_not_found")?;
    let (Some(id), Some(post_id), Some(reactor_id), Some(image_id), Some(reaction_type), Some(created_at)) = (
        row.o_id,
        row.o_post_id,
        row.o_reactor_id,
        row.o_image_id,
        row.o_reaction_type,
        row.o_created_at,
    ) else {
        return Err(incomplete("isureal_replace_realmoji"));
    };
    let reaction = RealMoji {
        id,
        post_id,
        reactor_id,
        image_id,
        reaction_type,
        created_at,
        replaced_at: row.o_replaced_at,
        deleted_at: row.o_deleted_at,
    };
    Ok((reaction, actor_user(db, actor).await?))
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct GetRealMojisRequest {
    #[serde(skip)]
    pub post_id: String,
    #[serde(skip)]
    pub before_created_at: Option<DateTime<Utc>>,
    #[serde(skip)]
    pub before_id: String,
}

impl Bindable for GetRealMojisRequest {
    fn bind(&mut self, b: &Binder) -> Result<(), String> {
        b.param("postId", &mut self.post_id)?;
        b.query("beforeCreatedAt", &mut self.before_created_at)?;
        b.query("beforeId", &mut self.before_id)
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GetRealMojisResponse {
    pub items: Vec<ReplaceRealMojiResponse>,
    pub has_more: bool,
}

pub async fn get_real_mojis_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    Bind(input): Bind<GetRealMojisRequest>,
) -> Result<Response, Error> {
    if input.before_created_at.is_none() != input.before_id.is_empty() {
        return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_pagination"));
    }
    let allowed = post_permissions_on_pool(&h.db, &session.user_id, &input.post_id)
        .await?
        .can_view;
    if !allowed {
        return Err(new_api_error(
            StatusCode::FORBIDDEN,
            "interaction_forbidden",
        ));
    }
    // 有効な期間の投稿なら状態の持ち主のメモリで（段階2h。下の SQL と同じ条件・並び・件数）。
    // perf-2：応答の項目をロックの中で直接作る（RealMoji と User を複製しない）
    let cached = crate::state::owner().and_then(|state| {
        state.post_realmojis_with(
            &input.post_id,
            input.before_created_at,
            &input.before_id,
            new_real_moji_response,
        )
    });
    let mut items = match cached {
        Some(items) => items,
        None => {
            crate::replica::guard_read_sql_fallback()?;
            select_current_real_mojis(
                &h.db,
                "AND r.post_id=$1 AND ($2::timestamptz IS NULL OR (r.created_at,r.id)<($2,$3)) ORDER BY r.created_at DESC,r.id DESC LIMIT 51",
                args![&input.post_id, input.before_created_at, &input.before_id],
            )
            .await?
            .iter()
            .map(|reaction| new_real_moji_response(&reaction.real_moji, &reaction.reactor))
            .collect()
        }
    };
    let has_more = items.len() > 50;
    if has_more {
        items.truncate(50);
    }
    json(StatusCode::OK, GetRealMojisResponse { items, has_more })
}

#[derive(Default, Deserialize)]
#[serde(default)]
pub struct DeleteRealMojiRequest {
    #[serde(skip)]
    pub real_moji_id: String,
}

impl Bindable for DeleteRealMojiRequest {
    fn bind(&mut self, b: &Binder) -> Result<(), String> {
        b.param("realMojiId", &mut self.real_moji_id)
    }
}

pub async fn delete_real_moji_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    Bind(input): Bind<DeleteRealMojiRequest>,
) -> Result<Response, Error> {
    let actor = &session.user_id;
    // 延長戦 F3：関数 1 往復（isureal_delete_realmoji）
    let row: crate::relationship::DeleteCall =
        sqlx::query_as("SELECT * FROM isureal_delete_realmoji($1, $2)")
            .bind(actor)
            .bind(&input.real_moji_id)
            .fetch_one(&h.db)
            .await?;
    let post_id = row.into_post_id()?;
    if let Some(state) = crate::state::owner() {
        // 投稿 ID は上で読んだ行から取る（元：refresh_engagement_of が RealMoji ID から投稿 ID を DB で引き直していた：refactor-R12）
        state.refresh_engagement(&post_id).await;
    }
    no_content(StatusCode::NO_CONTENT)
}
