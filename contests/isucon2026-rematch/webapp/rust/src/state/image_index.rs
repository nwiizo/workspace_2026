//! architect-cc 11（P-image-auth-mem）：画像 GET の可否を全履歴の索引で答える。`ISUREAL_IMAGE_INDEX=1` で有効（既定は無効）。
//!
//! - 起動時と初期化（reload）の後に、背景で全履歴を読む：削除されていない投稿の画像（所有者＝投稿者）と、
//!   現在の RealMoji の画像（所有者＝反応した人、投稿は削除されていない）。image_api の SQL と同じく
//!   `image_directory` の所有者が一致し、`image/jpeg` のものだけ。読み終わるまでは従来の SQL。
//! - 答えるのは「見える」場合だけ。索引に無い画像（プロフィール・未知・見えない）は従来どおり SQL で決める
//!   （署名の誤りの abuse ログ＝guard の順序は SQL 版と同じ）。
//! - 利用者の状態は応答の時に `Inner.users` で判定する（所有者がアクティブ、RealMoji は投稿者もアクティブ）。
//!   退会は通知なしで反映される。
//! - 取り消しは既存の無効化（`invalidate_image_authorizations`）と同じ位置で、コミットの後・応答の前に行う：
//!   投稿の書き込み（更新・削除）→ その投稿の画像と、その投稿への RealMoji の画像。RealMoji の作成（差し替え）→
//!   同じ人の前の画像。反応の読み直し（削除・差し替え）→ その投稿の RealMoji の画像。初期化 → 全部捨てて作り直す。
//! - 読み込み中の取り消しは投稿 ID で覚え、読み終えた索引から除いてから使う。
use super::*;
use futures_util::TryStreamExt;
use sqlx::Row;
use std::sync::LazyLock;

static ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var("ISUREAL_IMAGE_INDEX").as_deref() == Ok("1"));
/// 構築を blocking のスレッドで回す（既定）。`ISUREAL_IMAGE_INDEX_BLOCKING=0` で従来の tokio::spawn に戻す。
/// E715 #53268：tokio::spawn の構築の終盤 2.25 秒、asia1 の 1 秒ごとの phase の行と応答が止まり、
/// asia の 1 日目の開始（posting-window）が ready の 35ms 後まで遅れた。
static BLOCKING: LazyLock<bool> =
    LazyLock::new(|| std::env::var("ISUREAL_IMAGE_INDEX_BLOCKING").as_deref() != Ok("0"));

#[derive(Clone, Copy)]
struct Entry {
    post: u128,
    owner: u32,
    post_author: u32,
    realmoji: bool,
}

#[derive(Default)]
struct Users {
    ids: HashMap<String, u32>,
    names: Vec<String>,
}

impl Users {
    fn intern(&mut self, id: &str) -> u32 {
        if let Some(index) = self.ids.get(id) {
            return *index;
        }
        let index = self.names.len() as u32;
        self.names.push(id.to_owned());
        self.ids.insert(id.to_owned(), index);
        index
    }
}

#[derive(Default)]
struct Built {
    users: Users,
    entries: HashMap<u128, Entry>,
    // 投稿 → その投稿の画像と、その投稿への RealMoji の画像
    by_post: HashMap<u128, Vec<u128>>,
}

impl Built {
    fn add(&mut self, image: u128, entry: Entry) {
        self.entries.insert(image, entry);
        let images = self.by_post.entry(entry.post).or_default();
        if !images.contains(&image) {
            images.push(image);
        }
    }

    fn remove_post(&mut self, post: u128, realmojis_only: bool) {
        let Some(images) = self.by_post.get_mut(&post) else {
            return;
        };
        images.retain(|image| {
            let remove = self
                .entries
                .get(image)
                .is_none_or(|entry| entry.realmoji || !realmojis_only);
            if remove {
                self.entries.remove(image);
            }
            !remove
        });
        if images.is_empty() {
            self.by_post.remove(&post);
        }
    }
}

#[derive(Default)]
pub(super) struct ImageIndex {
    epoch: u64,
    ready: Option<Built>,
    // 読み込み中に取り消された投稿（読み終えた索引から除く）
    building: Option<HashSet<u128>>,
}

fn uuid(id: &str) -> Option<u128> {
    ::uuid::Uuid::parse_str(id)
        .ok()
        .filter(|parsed| parsed.hyphenated().to_string() == id)
        .map(|parsed| parsed.as_u128())
}

impl ImageIndex {
    /// census：読み終えた索引の画像の件数と投稿の件数（読み込み中・無効なら 0）
    pub(super) fn census(&self) -> (usize, usize) {
        self.ready
            .as_ref()
            .map_or((0, 0), |built| (built.entries.len(), built.by_post.len()))
    }

    /// census：読み終えた索引の確保した容量からの概算のバイト数（ハッシュ表の枠と投稿ごとの Vec。利用者の名前は除く）
    pub(super) fn approx_bytes(&self) -> usize {
        self.ready.as_ref().map_or(0, |built| {
            let entries = built.entries.capacity() * (std::mem::size_of::<(u128, Entry)>() + 1);
            let by_post = built.by_post.capacity() * (std::mem::size_of::<(u128, Vec<u128>)>() + 1);
            let images: usize = built.by_post.values().map(|images| images.capacity() * 16).sum();
            entries + by_post + images
        })
    }

    fn revoke(&mut self, post: &str, realmojis_only: bool) {
        let Some(post) = uuid(post) else {
            return;
        };
        if let Some(building) = &mut self.building {
            building.insert(post);
        }
        if let Some(built) = &mut self.ready {
            built.remove_post(post, realmojis_only);
        }
    }
}

/// 全履歴を読む。結合は PG でなくここで行う（I6）：PG 側の `realmojis ⋈ posts ⋈ image_directory` は 2 列の結合条件で
/// 行数を 530 と見積もり、索引順の merge join＋nested loop になって #52287 で 89 秒（posts 側 12.7 秒）かかり、
/// 2 vCPU の asia2 の 1 コアを走行の大半で占めていた（asia2 は開始 20 秒で idle 3〜21%、70 秒以降 0%）。
/// 3 表をそれぞれ単純に全件走査して流し、asia1 のメモリで結合する（image_directory 約 184 万行 → 約 50MB、一時）。
/// 条件は元の SQL と同じ：投稿は削除されていないもの、RealMoji は現在のもので投稿が削除されていないもの、
/// どちらも `image_directory` の所有者が一致し `image/jpeg` のものだけ。
async fn build(db: &PgPool) -> Result<Built, Error> {
    let mut built = Built::default();
    // 1) JPEG 画像の所有者（投稿・RealMoji・プロフィールの全部）
    let mut owners: HashMap<u128, u32> = HashMap::default();
    owners.reserve(2_000_000);
    let mut rows =
        sqlx::query("SELECT id, owner_user_id FROM image_directory WHERE media_type = 'image/jpeg'")
            .fetch(db);
    while let Some(row) = rows.try_next().await? {
        let (image, owner): (String, String) = (row.try_get(0)?, row.try_get(1)?);
        if let Some(image) = uuid(&image) {
            let owner = built.users.intern(&owner);
            owners.insert(image, owner);
        }
    }
    drop(rows);
    // 2) 削除されていない投稿：画像は所有者が投稿者のものだけ。投稿者は 3) の RealMoji が引く
    let mut authors: HashMap<u128, u32> = HashMap::default();
    authors.reserve(700_000);
    let mut rows =
        sqlx::query("SELECT image_id, id, author_id FROM posts WHERE deleted_at IS NULL").fetch(db);
    while let Some(row) = rows.try_next().await? {
        let (image, post, author): (String, String, String) =
            (row.try_get(0)?, row.try_get(1)?, row.try_get(2)?);
        let Some(post) = uuid(&post) else {
            continue;
        };
        let author = built.users.intern(&author);
        authors.insert(post, author);
        if let Some(image) = uuid(&image)
            && owners.get(&image) == Some(&author)
        {
            built.add(
                image,
                Entry {
                    post,
                    owner: author,
                    post_author: author,
                    realmoji: false,
                },
            );
        }
    }
    drop(rows);
    // 3) 現在の RealMoji：投稿が削除されておらず、画像の所有者が反応した人のものだけ
    let mut rows = sqlx::query(
        "SELECT image_id, post_id, reactor_id FROM realmojis \
         WHERE replaced_at IS NULL AND deleted_at IS NULL",
    )
    .fetch(db);
    while let Some(row) = rows.try_next().await? {
        let (image, post, reactor): (String, String, String) =
            (row.try_get(0)?, row.try_get(1)?, row.try_get(2)?);
        let (Some(image), Some(post)) = (uuid(&image), uuid(&post)) else {
            continue;
        };
        let Some(&post_author) = authors.get(&post) else {
            continue;
        };
        let owner = built.users.intern(&reactor);
        if owners.get(&image) != Some(&owner) {
            continue;
        }
        built.add(
            image,
            Entry {
                post,
                owner,
                post_author,
                realmoji: true,
            },
        );
    }
    Ok(built)
}

/// 構築を背景で走らせ、終わったら `done` を呼ぶ。`blocking` なら runtime の worker を使わず、blocking のスレッドで
/// `Handle::block_on` する（SQL の I/O は runtime の driver のまま、行の処理と表の確保は worker の外）
fn spawn_build(
    db: PgPool,
    blocking: bool,
    done: impl FnOnce(Result<Built, Error>) + Send + 'static,
) {
    if blocking {
        let handle = tokio::runtime::Handle::current();
        tokio::task::spawn_blocking(move || done(handle.block_on(build(&db))));
    } else {
        tokio::spawn(async move { done(build(&db).await) });
    }
}

impl OwnerState {
    /// 索引を背景で作り直す（起動時と初期化の後）。無効なら何もしない
    pub(super) fn spawn_image_index_build(self: &Arc<Self>) {
        if !*ENABLED {
            return;
        }
        let epoch = {
            let mut index = self.image_index.lock().unwrap();
            index.epoch += 1;
            index.ready = None;
            index.building = Some(HashSet::new());
            index.epoch
        };
        let state = Arc::clone(self);
        let started = std::time::Instant::now();
        spawn_build(self.db.clone(), *BLOCKING, move |built| {
            let mut index = state.image_index.lock().unwrap();
            if index.epoch != epoch {
                return;
            }
            let revoked = index.building.take().unwrap_or_default();
            match built {
                Ok(mut built) => {
                    for post in revoked {
                        built.remove_post(post, false);
                    }
                    logger::info(&format!(
                        "image index ready: {} images in {:.1}s",
                        built.entries.len(),
                        started.elapsed().as_secs_f64()
                    ));
                    index.ready = Some(built);
                }
                Err(err) => logger::error("image index build failed", &err),
            }
        });
    }

    /// 試験用：背景ではなくその場で作る
    #[cfg(test)]
    pub(super) async fn image_index_build_now(&self) -> Result<usize, Error> {
        let built = build(&self.db).await?;
        let len = built.entries.len();
        let mut index = self.image_index.lock().unwrap();
        index.building = None;
        index.ready = Some(built);
        Ok(len)
    }

    /// 初期化の前：索引を捨て、読み込み中の結果も使わない
    pub(super) fn image_index_clear(&self) {
        let mut index = self.image_index.lock().unwrap();
        index.epoch += 1;
        index.ready = None;
        index.building = None;
    }

    /// 投稿の更新・削除の後：その投稿の画像と、その投稿への RealMoji の画像を外す
    pub(super) fn image_index_revoke_post(&self, post_id: &str) {
        if *ENABLED {
            self.image_index.lock().unwrap().revoke(post_id, false);
        }
    }

    /// 反応の読み直し（削除・差し替え）の後：その投稿への RealMoji の画像を外す
    pub(super) fn image_index_revoke_realmojis(&self, post_id: &str) {
        if *ENABLED {
            self.image_index.lock().unwrap().revoke(post_id, true);
        }
    }

    /// 作成した投稿の画像を入れる（読み込み中なら入れない＝SQL に任せる）
    pub(super) fn image_index_add_post(&self, post: &Post) {
        if !*ENABLED {
            return;
        }
        let (Some(image), Some(post_id)) = (uuid(&post.image_id), uuid(&post.id)) else {
            return;
        };
        let mut index = self.image_index.lock().unwrap();
        if let Some(built) = &mut index.ready {
            let author = built.users.intern(&post.author_id);
            built.add(
                image,
                Entry {
                    post: post_id,
                    owner: author,
                    post_author: author,
                    realmoji: false,
                },
            );
        }
    }

    /// 作成した RealMoji：同じ人の前の画像を外し、新しい画像を入れる。読み込み中は投稿ごと取り消しとして覚える
    pub(super) fn image_index_replace_realmoji(
        &self,
        post_author: &str,
        reaction: &crate::realmoji::RealMoji,
    ) {
        if !*ENABLED {
            return;
        }
        let mut index = self.image_index.lock().unwrap();
        let Some(post) = uuid(&reaction.post_id) else {
            return;
        };
        if let Some(building) = &mut index.building {
            building.insert(post);
        }
        let Some(built) = &mut index.ready else {
            return;
        };
        let owner = built.users.intern(&reaction.reactor_id);
        let post_author = built.users.intern(post_author);
        let new_image = uuid(&reaction.image_id);
        if let Some(images) = built.by_post.get_mut(&post) {
            let entries = &mut built.entries;
            images.retain(|image| {
                let previous = Some(*image) != new_image
                    && entries
                        .get(image)
                        .is_some_and(|entry| entry.realmoji && entry.owner == owner);
                if previous {
                    entries.remove(image);
                }
                !previous
            });
        }
        if let Some(image) = new_image {
            built.add(
                image,
                Entry {
                    post,
                    owner,
                    post_author,
                    realmoji: true,
                },
            );
        }
    }

    /// 索引で「見える」と決まれば、画像 API の可否（所有者・署名鍵・種別）を返す。それ以外は None（SQL に任せる）
    pub(crate) fn indexed_image(&self, image_id: &str) -> Option<ImageAuthorization> {
        if !*ENABLED || self.disabled.load(Ordering::Acquire) {
            return None;
        }
        let image = uuid(image_id)?;
        let (entry, owner, post_author) = {
            let index = self.image_index.lock().unwrap();
            let built = index.ready.as_ref()?;
            let entry = *built.entries.get(&image)?;
            (
                entry,
                built.users.names[entry.owner as usize].clone(),
                built.users.names[entry.post_author as usize].clone(),
            )
        };
        let inner = self.inner.read().unwrap();
        let user = inner.users.get(&owner).filter(|user| user.status == "active")?;
        if entry.realmoji && !inner.users.get(&post_author).is_some_and(|u| u.status == "active") {
            return None;
        }
        Some(ImageAuthorization {
            owner_user_id: owner,
            secret_key_hash: user.secret_key_hash.clone(),
            media_type: "image/jpeg".to_owned(),
        })
    }
}

#[cfg(test)]
mod tests;
