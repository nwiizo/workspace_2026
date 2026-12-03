//! 投稿の作成：本体の検証・保存、先回りの署名、DB への書き込み、メモリと複製への反映、応答
use super::*;
use crate::db::{f64_to_numeric, numeric_to_f64};
use crate::jpeg;
use crate::bind::FileHeader;

pub async fn create_post_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
    headers: axum::http::HeaderMap,
    early: Option<Extension<EarlySign>>,
    Bind(input): Bind<CreatePostRequest>,
) -> Result<Response, Error> {
    let _total = crate::phase::POST_TOTAL.timer();
    crate::replica::request_stage("post_validate");
    let _total_edge = (h.config.region != "asia").then(|| crate::phase::POST_TOTAL_EDGE.timer());
    // E516：門（posting_window_api）が処理中の投稿の数を見る
    let _in_flight = crate::posting_window_api::PostInFlight::start(&h.config.region);
    let Some(image) = &input.image else {
        return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_post"));
    };
    if !valid_user_text(&input.caption, 0, 1000) {
        return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_post"));
    }
    match input.visibility.as_str() {
        "friends" | "friends_of_friends" | "public" => {}
        _ => return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_post")),
    }
    let location = PostLocation {
        kind: input.location_kind.clone(),
        latitude: input.latitude,
        longitude: input.longitude,
        locality: input.locality.clone(),
    };
    if !location.valid() {
        return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_post"));
    }
    let image_data = image.open();
    // X6'：署名の材料（作者の鍵・画像 ID・exp）を送り先に渡し、検証と同時に署名も計算してもらう。鍵は持ち主のメモリから
    // だけ引く（DB は引かない。持ち主でないプロセスや試験では頼まず、従来どおり応答時に計算する。pg18 の verify-x6 の指摘）
    // EB：欧米の受け口が本体を手元に同期して書き、本体を抜いて送ってきた投稿。画像 ID は受け口が決めたもの
    let edge_body = match crate::edge_body::trusted(&headers, crate::edge_post::token(), image_data.len()) {
        Some(Some(body)) => Some(body),
        // 信じない設定：受け口に本体付きで送り直させる
        Some(None) => return Err(new_api_error(StatusCode::MISDIRECTED_REQUEST, "edge_body_rejected")),
        None => None,
    };
    // 見出しの時点で署名を頼んであれば（`early_post_sign`）その画像 ID を使い、ここでは頼み直さない
    let early = early.filter(|_| edge_body.is_none()).map(|Extension(early)| early.0);
    let image_id = edge_body
        .as_ref()
        .map(|body| body.image_id.clone())
        .or_else(|| early.clone())
        .unwrap_or_else(crate::row_id::new_row_id);
    let sign = owner()
        .and_then(|state| state.user(&session.user_id))
        .and_then(|user| crate::image_signature::image_signing_key(&user.secret_key_hash).ok())
        .map(|key| jpeg::SignRequest {
            key,
            image_id: image_id.clone(),
            exp: crate::image_signature::image_exp_at(chrono::Utc::now().timestamp()),
        })
        .filter(|_| early.is_none());
    let started = std::time::Instant::now();
    // 延長戦 4：欧米の受け口が同じ関数で検証済みなら、手元の検証（asia1 の CPU）を省く
    crate::replica::request_stage("post_jpeg");
    let trusted = match &edge_body {
        Some(body) => Some(jpeg::Image { width: body.image.width, height: body.image.height }),
        None => crate::edge_post::trusted_dims(&headers, image_data.len()),
    };
    let decoded = match trusted {
        Some(img) => {
            crate::phase::JPEG_EDGE_TRUSTED.since(started);
            // E869：受け口が署名も計算して渡していれば（利用者・画像 ID・exp が一致したときだけ）依頼を省く
            let sign = sign.filter(|request| {
                edge_body.is_none()
                    || !crate::edge_post::prime_trusted_sign(&headers, &session.user_id, request)
            });
            // 検証は省いても、応答に載せる署名は欧米へ頼んでおく（延長戦 6）
            let _ = jpeg::sign_offload(sign);
            Ok(img)
        }
        None => jpeg::decode_signing(image_data.clone(), sign).await,
    };
    crate::phase::POST_JPEG.since(started);
    let img = match decoded {
        Ok(img) => img,
        Err(_) => return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_post")),
    };
    if img.width > 4096 || img.height > 4096 {
        return Err(new_api_error(StatusCode::BAD_REQUEST, "invalid_post"));
    }

    let user_id = &session.user_id;
    // 画像本体（約357KB）は、利用者・投稿期間のロックを取る前に別に書く（E31）。
    // 投稿期間の行を FOR SHARE で握ったまま本体を書くと、期間の開始（旧期間の UPDATE）と後続の投稿を待たせるため。
    // 投稿行が無い画像は外から見えない（画像 API は投稿・プロフィール・RealMoji への紐付けで可否を判定する）。
    // 投稿が失敗したら下で画像の行を消す。
    // （検証と並行して本体を書く案は、DB が詰まると書き込みが前倒しで集中して平均が悪化したので入れない。ccarch-N17 の計測）
    let started = std::time::Instant::now();
    // 延長戦 (9)：持ち主があり本体を外に置くなら、本体だけを先に書き、参照は投稿と同じトランザクションで入れる
    let owner_state = owner();
    let same_tx = edge_body.is_none() && owner_state.is_some() && crate::image_blob::same_tx_enabled();
    // E540（E538 の最終日：asia の投稿 0.95〜0.99 秒、参照の commit の待ちと投稿の tx を順に待っていた）：
    // `ISUREAL_POST_REF_OVERLAP=1` なら本体の PUT の後、参照の commit を待たずに投稿の tx を始め、両方を待ってから応答する
    // （posts.image_id に外部キーは無い。本体は投稿の commit より前に書き終える）
    static REF_OVERLAP: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var("ISUREAL_POST_REF_OVERLAP").as_deref() == Ok("1"));
    let mut pending_ref = None;
    crate::replica::request_stage("post_blob");
    if let Some(edge_body) = &edge_body {
        crate::image_blob::insert_ref_deferred(
            &h.db, &h.config.region, &image_id, user_id, edge_body.gc_nonce.as_deref(),
        ).await?;
        crate::image_cache::mark_edge_body_external(&image_id);
    } else if same_tx {
        crate::image_blob::put_body(&image_id, image_data.clone()).await?;
    } else {
        if *REF_OVERLAP && owner_state.is_some() {
            pending_ref = crate::image_blob::put_and_enqueue_ref(
                &h.db,
                &h.config.region,
                &image_id,
                user_id,
                image_data.clone(),
            )
            .await?;
        }
        if pending_ref.is_none() {
            crate::image_blob::insert_standalone(&h.db, &h.config.region, &image_id, user_id, image_data.clone()).await?;
        }
    }
    crate::phase::POST_BLOB.since(started);
    let tx_timer = crate::phase::POST_TX.timer();
    let post_tx = async { crate::replica::request_stage("post_tx"); match owner_state {
        Some(state) if same_tx => {
            insert_post_with_image_by_owner(state, post_db(&h.db, &h.config.region), user_id, &image_id, &input, &location)
                .await
        }
        Some(state) => {
            insert_post_ordered_by_owner(state, post_db(&h.db, &h.config.region), user_id, &image_id, &input, &location).await
        }
        None => {
            async {
                let mut tx = h.db.begin().await?;
                // 行ロックと取得を1文にまとめる（元：ロック → get_user）
                let mut user: User = sqlx::query_as(&crate::user::SELECT_USER_FOR_UPDATE_SQL)
                .bind(user_id)
                .fetch_one(&mut *tx)
                .await?;
                if user.status != "active" {
                    return Err(sqlx::Error::RowNotFound.into());
                }
                user.set_image_key()?;
                // 投稿期間の終了（UPDATE）とだけ競合すればよいので FOR SHARE にする。
                // 同じ利用者の投稿・削除は users の行ロックで直列化されるため、件数は同じ文で数える。
                const WINDOW_SQL: &str = r#"
   SELECT w.id, w.starts_at, w.on_time_deadline, c.active, c.deleted
   FROM posting_windows w
   CROSS JOIN LATERAL (
     SELECT count(*) FILTER (WHERE p.deleted_at IS NULL) AS active,
            count(*) FILTER (WHERE p.deleted_at IS NOT NULL) AS deleted
     FROM posts p JOIN posting_windows pw ON pw.id = p.posting_window_id
     WHERE p.author_id = $2 AND pw.local_date = w.local_date
   ) c
   WHERE w.region = $1 AND w.ended_at IS NULL
   FOR SHARE OF w
  "#;
                let mut window: Option<Window> = sqlx::query_as(WINDOW_SQL)
                    .bind(&user.region)
                    .bind(user_id)
                    .fetch_optional(&mut *tx)
                    .await?;
                if window.is_none() {
                    window = sqlx::query_as(WINDOW_SQL)
                        .bind(&user.region)
                        .bind(user_id)
                        .fetch_optional(&mut *tx)
                        .await?;
                }
                let Some(window) = window else {
                    return Err(new_api_error(StatusCode::CONFLICT, "post_slot_unavailable"));
                };
                // DB は マイクロ秒で保存するため、応答も保存値と同じ精度にそろえる
                let posted_at = DateTime::from_timestamp_micros(Utc::now().timestamp_micros())
                    .ok_or_else(|| anyhow::anyhow!("invalid timestamp"))?;
                if window.active != 0 || window.deleted >= 2 || posted_at < window.starts_at {
                    return Err(new_api_error(StatusCode::CONFLICT, "post_slot_unavailable"));
                }
                let post_id = crate::row_id::new_row_id();
                let latitude = f64_to_numeric(location.latitude);
                let longitude = f64_to_numeric(location.longitude);
                sqlx::query(
                    r#"
   INSERT INTO posts (id, author_id, posting_window_id, image_id, caption, visibility,
                      location_kind, latitude, longitude, locality, posted_at)
   VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11)
  "#,
                )
                .bind(&post_id)
                .bind(user_id)
                .bind(&window.id)
                .bind(&image_id)
                .bind(&input.caption)
                .bind(&input.visibility)
                .bind(&location.kind)
                .bind(&latitude)
                .bind(&longitude)
                .bind(&location.locality)
                .bind(posted_at)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                Ok::<_, Error>((user, window, posted_at, post_id, latitude, longitude))
            }
            .await
        }
    } };
    let (committed, ref_result) = match pending_ref {
        Some(pending) => {
            let tracked_tx = async {
                let result = post_tx.await;
                crate::replica::request_stage("post_ref_wait");
                result
            };
            let (committed, ref_result) = tokio::join!(tracked_tx, pending.wait());
            (committed, Some(ref_result))
        }
        None => (post_tx.await, None),
    };
    drop(tx_timer);
    // E540：投稿は通ったのに参照の commit だけが失敗したら、従来の 1 件ずつの経路で参照を入れ直す（だめならエラー）
    if committed.is_ok()
        && let Some(Err(_)) = ref_result
    {
        crate::replica::request_stage("post_ref_retry");
        crate::image_blob::insert_ref_standalone(&h.db, &h.config.region, &image_id, user_id).await?;
    }
    let (user, window, posted_at, post_id, latitude, longitude) = match committed {
        Ok(values) => values,
        Err(err) => {
            crate::replica::request_stage("post_cleanup");
            let _ = sqlx::query(
                "DELETE FROM image_objects WHERE id = $1 AND NOT EXISTS (SELECT 1 FROM posts WHERE image_id = $1)",
            )
            .bind(&image_id)
            .execute(&h.db)
            .await;
            return Err(err);
        }
    };
    // 挿入した値から応答を作る（元：挿入後に get_post で読み直し）
    let post = Post {
        id: post_id,
        author_id: user_id.clone(),
        posting_window_id: window.id,
        image_id: image_id.clone(),
        caption: input.caption.clone(),
        visibility: input.visibility.clone(),
        post_location: PostLocation {
            kind: location.kind.clone(),
            latitude: numeric_to_f64(latitude),
            longitude: numeric_to_f64(longitude),
            locality: location.locality.clone(),
        },
        posted_at,
        on_time_deadline: window.on_time_deadline,
        window_ended_at: None,
    };
    // 持ち主のメモリへは書いた値をそのまま入れる（DB の読み直し3文を省く、ccarch-N17）
    crate::replica::request_stage("post_publish");
    crate::state::sync::after_post_created(&post).await;
    crate::replica::request_stage("post_cache");
    // EB の投稿は本体を持っていない（読み出しは asia2→受け口から取る）
    if edge_body.is_none() {
        crate::image_cache::write_uploaded(&image_id, &image_data, image.retained_bytes()).await;
    }
    crate::replica::request_stage("post_response");
    wait_pending_signature(&image_id).await;
    json(StatusCode::CREATED, new_post_response(&post, &user))
}


#[derive(Default, Deserialize)]
#[serde(default)]
pub struct CreatePostRequest {
    #[serde(skip)]
    pub image: Option<FileHeader>,
    #[serde(skip)]
    pub caption: String,
    #[serde(skip)]
    pub visibility: String,
    #[serde(skip)]
    pub location_kind: String,
    #[serde(skip)]
    pub latitude: Option<f64>,
    #[serde(skip)]
    pub longitude: Option<f64>,
    #[serde(skip)]
    pub locality: Option<String>,
}

impl Bindable for CreatePostRequest {
    fn bind(&mut self, b: &Binder) -> Result<(), String> {
        b.form_file("image", &mut self.image)?;
        b.form("caption", &mut self.caption)?;
        b.form("visibility", &mut self.visibility)?;
        b.form("location_kind", &mut self.location_kind)?;
        b.form("latitude", &mut self.latitude)?;
        b.form("longitude", &mut self.longitude)?;
        b.form("locality", &mut self.locality)
    }
}
