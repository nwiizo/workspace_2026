//! ハンドラーが DB に書いた後に呼ぶ、持ち主のメモリの同期（利用者・セッション・投稿・反応・関係・期間・初期化）と、
//! 持ち主のメモリから利用者を読む近道
use super::*;

/// 読み取り専用の `get_user`：持ち主が有効ならメモリから、そうでなければ DB から（結果は同じ）
pub async fn get_user_fast(db: &PgPool, user_id: &str) -> Result<User, Error> {
    match owner() {
        Some(state) => state
            .user(user_id)
            .ok_or_else(|| sqlx::Error::RowNotFound.into()),
        None => {
            crate::replica::guard_read_sql_fallback()?;
            crate::user::get_user(db, user_id).await
        }
    }
}

/// プロフィール画像を消した handler が、その画像だけ可否キャッシュから外す（連続した変更で中間の画像を
/// refresh_user の前後比較が取りこぼすため。architect-cc 28a0b43 の指摘）
pub fn forget_image_authorization(image_id: &str) {
    if let Some(state) = owner() {
        state.forget_image_authorizations([image_id.to_owned()]);
    }
}

/// 書き込みの後（コミット後・応答前）に呼ぶ
pub async fn after_user_write(user_id: &str) {
    if let Some(state) = owner() {
        state.refresh_user(user_id).await;
    }
}

pub async fn after_session_write(user_id: &str) {
    if let Some(state) = owner() {
        state.refresh_sessions(user_id).await;
    }
}

/// 投稿の更新（本文・公開範囲）の後。画像の可否は投稿の生存と作者の状態だけで決まるので消さない（architect-cc 11a）
pub async fn after_post_write(author_id: &str, post_id: &str) {
    if let Some(state) = owner() {
        state.memories_post_changed(author_id);
        state.refresh_post(post_id).await;
        state.refresh_day_counts(author_id).await;
    }
}

/// 投稿の削除の後。投稿の画像とその投稿への RealMoji の画像が見えなくなる（約190回/走行なので全消去）
pub async fn after_post_deleted(author_id: &str, post_id: &str) {
    if let Some(state) = owner() {
        state.invalidate_image_authorizations();
        state.image_index_revoke_post(post_id);
        state.memories_post_changed(author_id);
        state.refresh_post(post_id).await;
        state.refresh_day_counts(author_id).await;
    }
}

/// 作成した投稿をメモリへ入れる（ccarch-N17）。DB の読み直し（投稿・反応者・件数の3文）の代わりに書いた値を使う
pub async fn after_post_created(post: &Post) {
    if let Some(state) = owner() {
        state.record_created_post(post).await;
        crate::qtrace::post_created(&post.author_id, &post.posting_window_id);
    }
}

/// 承認（逆申請の自動承認を含む）のコミット後に現在の関係を反映する。
/// 保留・却下・取り消しは関係を変えないので呼ばない。
pub(crate) async fn after_friendship_created(
    a: &str, b: &str,
) -> Option<crate::replica::relationship_ack::RelationshipAck> {
    after_relationship_write(a, b).await
}

pub(crate) async fn after_relationship_write(
    a: &str, b: &str,
) -> Option<crate::replica::relationship_ack::RelationshipAck> {
    let state = owner()?;
    if state_lane().is_some() {
        let (a, b) = (a.to_owned(), b.to_owned());
        return on_state_lane(async move { state.refresh_relationship_ack(&a, &b).await }).await;
    }
    state.refresh_relationship_ack(a, b).await
}

/// コメントの作成のコミット後に、書いた行でメモリを更新する（`OwnerState::record_comment`、ccarch-N18）
pub async fn after_comment_created(comment: &crate::comment_model::Comment) {
    let Some(state) = owner() else {
        return;
    };
    if state_lane().is_some() {
        let comment = comment.clone();
        return on_state_lane(async move { state.record_comment(&comment).await }).await;
    }
    state.record_comment(comment).await;
}

/// RealMoji の作成のコミット後に、書いた行でメモリを更新する（`OwnerState::record_realmoji`、ccarch-N18）
pub async fn after_realmoji_created(reaction: &crate::realmoji::RealMoji) {
    let Some(state) = owner() else {
        return;
    };
    if state_lane().is_some() {
        let reaction = reaction.clone();
        return on_state_lane(async move { state.record_realmoji(&reaction).await }).await;
    }
    state.record_realmoji(reaction).await;
}

/// 依頼 P（investigator、11/11）：書き込みの後の持ち主の状態の更新（組・投稿ごとの分割ロック、状態のプールでの読み直し、
/// `inner` の書き込み、差分の publish）を、`ISUREAL_STATE_LANE` に挙げた地域の優先の実行系（`lane::region_priority`、
/// 例 `europe`）で動かす。未設定・その地域が優先でないなら呼び出し元の実行系のまま。
/// asia1 の CPU が飽和する asia の 5 日目に、main の実行系で番を待つ asia のタスクが分割ロック（tokio の Mutex は解放時に
/// 次の待ち手へ渡る）と状態のプールの接続を持ったまま止まり、同じ区間を通る欧米の承認・フォロー・コメント・RealMoji が
/// asia と同じだけ待った（E887・E894・E895 で承認の区間の待ちが asia・欧州とも 1.2〜1.9 秒）。
/// 区間の中身・ロックの順序は変えず、呼び出し元は完了を待ってから応答する（応答より前にメモリへ反映する点は従来どおり）。
fn state_lane() -> Option<&'static tokio::runtime::Handle> {
    static LANE: std::sync::LazyLock<Option<tokio::runtime::Handle>> =
        std::sync::LazyLock::new(|| {
            std::env::var("ISUREAL_STATE_LANE")
                .ok()
                .and_then(|region| crate::lane::region_priority(region.trim()))
        });
    LANE.as_ref()
}

async fn on_state_lane<F>(future: F) -> F::Output
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    let Some(lane) = state_lane() else {
        return future.await;
    };
    match lane.spawn(future).await {
        Ok(output) => output,
        Err(err) => match err.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(err) => panic!("state lane task failed: {err}"),
        },
    }
}

pub async fn after_window_write() {
    if let Some(state) = owner() {
        state.refresh_windows().await;
    }
}

pub async fn after_initialize() {
    if let Some(state) = OWNER.get() {
        state.reload().await;
    }
}
