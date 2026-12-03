use std::sync::Arc;

use anyhow::Context as _;
use axum::Extension;
use axum::body::Body;
use axum::extract::{Request, State};
use axum::http::{StatusCode, header};
use axum::response::Response;
use bytes::Bytes;
use futures_util::{StreamExt, stream};

use crate::api_error::{Error, new_abuse_error, new_api_error};
use crate::context::HandlerContext;
use crate::jpeg;
use crate::request_drain::{RejectedTail, drain_rejected_tail};
use crate::response::no_content;
use crate::session::Session;

async fn read_profile_image(body: Body, tail: RejectedTail) -> Result<Bytes, Error> {
    let mut stream = body.into_data_stream();
    let mut prefix_len = 0;
    let mut chunks = Vec::with_capacity(2);
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.context("failed to read request body")?;
        // Only SOI is necessary: jpeg-decoder accepts non-marker bytes after it.
        // The response does not wait for the tail; an unread later I/O error can
        // therefore no longer take precedence over this invalid-image response.
        for byte in chunk.iter().take(2 - prefix_len) {
            if *byte != [0xff, 0xd8][prefix_len] {
                drain_rejected_tail(stream, tail);
                return Err(new_abuse_error(
                    StatusCode::BAD_REQUEST,
                    "invalid_profile_image",
                    "invalid_image",
                ));
            }
            prefix_len += 1;
        }
        if !chunk.is_empty() {
            chunks.push(chunk);
        }
        if prefix_len == 2 {
            // Replay the original Bytes into the existing collector: a large
            // first chunk stays shared, without another growing body buffer.
            let body = Body::from_stream(
                stream::iter(chunks.into_iter().map(Ok::<_, axum::Error>)).chain(stream),
            );
            return axum::body::to_bytes(body, usize::MAX)
                .await
                .context("failed to read request body")
                .map_err(Into::into);
        }
    }
    // Empty/one-byte bodies still go through the existing JPEG rejection path.
    Ok(chunks.pop().unwrap_or_default())
}

pub async fn put_profile_image_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    req: Request,
) -> Result<Response, Error> {
    if req
        .headers()
        .get(header::CONTENT_TYPE)
        .map(|value| value.as_bytes())
        != Some(b"image/jpeg")
    {
        return Err(new_api_error(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
        ));
    }
    // I4：直受け（asia1 の :80）では拒否後の本文を読み捨てず、応答が届いてから閉じる。nginx 経由は従来どおり読み捨てる
    let tail = RejectedTail::of_request(&req);
    let data = read_profile_image(req.into_body(), tail).await?;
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
        Err(_) => {
            return Err(new_abuse_error(
                StatusCode::BAD_REQUEST,
                "invalid_profile_image",
                "invalid_image",
            ));
        }
    };
    if img.width > 512 || img.height > 512 {
        return Err(new_api_error(
            StatusCode::BAD_REQUEST,
            "invalid_profile_image",
        ));
    }

    let user_id = &session.user_id;
    // 画像本体は利用者の行ロックの前に別に書く（投稿の E31 と同じ。research R3：4日目に行ロックの待ちが連なる）。
    // 本体だけでは閲覧できない（可否は users.profile_image_id で決まる）ので、失敗したら参照の無い本体を消す。
    // A7：新規の本体は外部の耐久ファイルへ（有効なとき）。利用者の行ロックの前に別に書く
    crate::image_blob::insert_standalone(&h.db, &h.config.region, &image_id, user_id, data.clone()).await?;
    // 延長戦 F5（Y1 の残り）：行ロック→UPDATE→古い本体の DELETE→COMMIT の 4 往復を関数 1 回（isureal_set_profile_image）に
    let committed = async {
        let row: ProfileImageCall =
            sqlx::query_as("SELECT * FROM isureal_set_profile_image($1, $2)")
                .bind(user_id)
                .bind(&image_id)
                .fetch_one(&h.db)
                .await?;
        row.into_old_id()
    }
    .await;
    let old_id = match committed {
        Ok(old_id) => old_id,
        Err(err) => {
            let _ = sqlx::query(
                "DELETE FROM image_objects WHERE id = $1 AND NOT EXISTS (SELECT 1 FROM users WHERE profile_image_id = $1)",
            )
            .bind(&image_id)
            .execute(&h.db)
            .await;
            return Err(err);
        }
    };
    // 11a：この handler が消した古いプロフィール画像だけが見えなくなる（refresh_user は全消去しない）
    if let Some(old_id) = &old_id {
        crate::state::sync::forget_image_authorization(old_id);
    }
    crate::state::sync::after_user_write(&session.user_id).await;
    crate::image_cache::write_uploaded(&image_id, &data, data.len()).await;
    // 走行中に登録した利用者の最初の画像（置き換える古い画像が無い）は、本人の地域の複製だけを待てばよい
    let fresh_region = old_id.is_none().then(|| {
        crate::state::owner()
            .filter(|state| state.registered_in_run(user_id))
            .and_then(|state| state.user(user_id))
            .map(|user| user.region)
    });
    let mut response = no_content(StatusCode::NO_CONTENT)?;
    if let Some(Some(region)) = fresh_region {
        crate::replica::mark_fresh_user_write(&mut response, region);
    }
    Ok(response)
}

/// isureal_set_profile_image／isureal_delete_profile_image の戻り行（code：ok / not_found、ok なら古い画像 ID）
#[derive(sqlx::FromRow)]
struct ProfileImageCall {
    o_code: String,
    o_old_id: Option<String>,
}

impl ProfileImageCall {
    fn into_old_id(self) -> Result<Option<String>, Error> {
        match self.o_code.as_str() {
            "not_found" => Err(new_api_error(StatusCode::NOT_FOUND, "account_not_found")),
            _ => Ok(self.o_old_id),
        }
    }
}

pub async fn delete_profile_image_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
) -> Result<Response, Error> {
    let user_id = &session.user_id;
    // 延長戦 F5：関数 1 往復（isureal_delete_profile_image）
    let row: ProfileImageCall = sqlx::query_as("SELECT * FROM isureal_delete_profile_image($1)")
        .bind(user_id)
        .fetch_one(&h.db)
        .await?;
    let Some(image_id) = row.into_old_id()? else {
        return Err(new_api_error(StatusCode::NOT_FOUND, "account_not_found"));
    };
    // 11a：この handler が消したプロフィール画像だけが見えなくなる
    crate::state::sync::forget_image_authorization(&image_id);
    crate::state::sync::after_user_write(user_id).await;
    no_content(StatusCode::NO_CONTENT)
}

#[cfg(test)]
mod stream_tests;
