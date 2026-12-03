//! T05（architect P-memories-mem）：Memories を持ち主のメモリで返す。`ISUREAL_MEMORIES_MEM=1` で有効（既定は無効）。
//!
//! - 作者ごとに、初めての Memories 要求で全履歴（削除されていない投稿・現在の RealMoji・削除されていないコメント）を
//!   DB から読み、以後は書き込みの後の通知（`after_*`・`record_*`・`refresh_engagement`）で差分を当てる。
//! - 利用者（作者・反応した人・コメントの作者）の状態とプロフィールは、応答の時に `Inner.users` から引く。SQL 版の
//!   `JOIN users u ... u.status = 'active'` と同じく、退会・プロフィール変更は次の応答から反映される。
//! - 競合：作者ごとの版番号と全体の版。読み込みの SQL の前後で版が変わったら保存しない（その要求には読んだ値で答える）。
//!   作者が分からない通知（メモリに無い投稿への反応）は全体の版を進める。初期化（reload）で全部捨てる。
//! - 期間の終了で変わる `window_ended_at` は応答に使わない（`new_post_response` は on_time_deadline だけを使う）。
use super::*;
use crate::post_model::POST_COLUMNS;
use crate::comment_model::Comment;
use crate::memory_api::{GetMemoriesResponse, MemoryPostResponse};
use crate::realmoji::RealMoji;
use sqlx::{FromRow, Row};
use std::sync::LazyLock;

const PAGE_SIZE: usize = 50;
const EMBED_LIMIT: usize = 50;

static ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var("ISUREAL_MEMORIES_MEM").as_deref() == Ok("1"));
/// 保持する作者の上限（超えたら保存せず、読んだ値で答えるだけ）。RSS の上限の目安は md を参照
static MAX_AUTHORS: LazyLock<usize> = LazyLock::new(|| {
    std::env::var("ISUREAL_MEMORIES_MEM_AUTHORS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(2000)
});

/// メモリに無い作者を読む前に見るプロセスの RSS の上限（MiB、既定1,900）。超えていれば全履歴を読まず SQL 版で答える
/// （保持済みの作者はメモリのまま）。E96 #51036 は Memories の全履歴の保持で RSS 2.38GB に達し OOM（asia1 は 2.5〜2.7GB で
/// kill）。architect-cc 24b。MemoryHigh 2600M の下で reclaim に入る前に止める
static RSS_MAX_BYTES: LazyLock<u64> = LazyLock::new(|| {
    std::env::var("ISUREAL_MEMORIES_MEM_RSS_MAX")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(1900)
        .saturating_mul(1024 * 1024)
});

/// /proc/self/statm の resident（2列目、ページ数）× ページサイズ。読めない環境（Linux 以外）では None
fn resident_bytes() -> Option<u64> {
    let statm = std::fs::read_to_string("/proc/self/statm").ok()?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    // SAFETY: sysconf has no memory-safety preconditions.
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    u64::try_from(page)
        .ok()
        .filter(|page| *page > 0)
        .map(|page| pages.saturating_mul(page))
}

/// RSS が上限以下なら保存してよい。RSS が読めなければ作者数の上限だけで決める（従来どおり）
fn rss_allows_store(resident: Option<u64>, max: u64) -> bool {
    resident.is_none_or(|resident| resident <= max)
}

#[derive(Clone)]
pub(super) struct HistoryPost {
    post: Post,
    local_date: NaiveDate,
    realmojis: Vec<RealMoji>,
    comments: Vec<Comment>,
}

type PostKey = (DateTime<Utc>, String);

#[derive(Default)]
pub(super) struct AuthorHistory {
    // (posted_at, id) の昇順。応答は逆順に読む（SQL の ORDER BY p.posted_at DESC, p.id DESC）
    posts: BTreeMap<PostKey, HistoryPost>,
}

#[derive(Default)]
pub(super) struct MemoryIndex {
    authors: HashMap<String, AuthorHistory>,
    // 保持している作者の投稿 ID → (作者, 並びのキー)
    post_keys: HashMap<String, (String, PostKey)>,
    versions: HashMap<String, u64>,
    epoch: u64,
}

impl MemoryIndex {
    fn version(&self, author: &str) -> u64 {
        self.versions.get(author).copied().unwrap_or(0)
    }

    fn touch(&mut self, author: &str) {
        *self.versions.entry(author.to_owned()).or_default() += 1;
    }

    fn insert(&mut self, author: &str, history: AuthorHistory) {
        for (key, post) in &history.posts {
            self.post_keys
                .insert(post.post.id.clone(), (author.to_owned(), key.clone()));
        }
        self.authors.insert(author.to_owned(), history);
    }

    fn forget(&mut self, author: &str) {
        if let Some(history) = self.authors.remove(author) {
            for post in history.posts.values() {
                self.post_keys.remove(&post.post.id);
            }
        }
    }

    fn clear(&mut self) {
        self.authors.clear();
        self.post_keys.clear();
        self.versions.clear();
        self.epoch += 1;
    }

    /// 投稿の作者を引く。分からなければ全体の版を進めて None
    fn author_of(&mut self, known: Option<&str>, post_id: &str) -> Option<String> {
        let author = known
            .map(str::to_owned)
            .or_else(|| self.post_keys.get(post_id).map(|(author, _)| author.clone()));
        if author.is_none() {
            self.epoch += 1;
        }
        author
    }

    fn post_mut(&mut self, post_id: &str) -> Option<&mut HistoryPost> {
        let (author, key) = self.post_keys.get(post_id)?;
        self.authors.get_mut(author)?.posts.get_mut(key)
    }
}

fn select(
    history: &AuthorHistory,
    start: NaiveDate,
    end: NaiveDate,
    before: Option<&PostKey>,
) -> Vec<HistoryPost> {
    history
        .posts
        .iter()
        .rev()
        .filter(|(key, post)| {
            post.local_date >= start
                && post.local_date < end
                && before.is_none_or(|before| *key < before)
        })
        .take(PAGE_SIZE + 1)
        .map(|(_, post)| post.clone())
        .collect()
}

const REALMOJI_COLUMNS: &str = "r.id, r.post_id, r.reactor_id, r.image_id, r.reaction_type, \
     r.created_at, r.replaced_at, r.deleted_at";
const COMMENT_COLUMNS: &str = "c.id, c.post_id, c.author_id, c.body, c.created_at, c.deleted_at";

/// SQL 版（`list_memories`）と同じ条件の全期間：作者の削除されていない投稿、現在の RealMoji、削除されていないコメント。
/// 利用者の状態の条件は応答の時に当てる。
async fn load_author(db: &PgPool, author_id: &str) -> Result<AuthorHistory, Error> {
    let rows = sqlx::query(&format!(
        "SELECT {POST_COLUMNS}, w.local_date FROM posts p \
         JOIN posting_windows w ON w.id = p.posting_window_id \
         WHERE p.author_id = $1 AND p.deleted_at IS NULL"
    ))
    .bind(author_id)
    .fetch_all(db)
    .await?;
    let realmojis: Vec<RealMoji> = sqlx::query_as(&format!(
        "SELECT {REALMOJI_COLUMNS} FROM realmojis r JOIN posts p ON p.id = r.post_id \
         WHERE p.author_id = $1 AND p.deleted_at IS NULL \
         AND r.replaced_at IS NULL AND r.deleted_at IS NULL"
    ))
    .bind(author_id)
    .fetch_all(db)
    .await?;
    let comments: Vec<Comment> = sqlx::query_as(&format!(
        "SELECT {COMMENT_COLUMNS} FROM comments c JOIN posts p ON p.id = c.post_id \
         WHERE p.author_id = $1 AND p.deleted_at IS NULL AND c.deleted_at IS NULL"
    ))
    .bind(author_id)
    .fetch_all(db)
    .await?;
    let mut history = AuthorHistory::default();
    let mut keys = HashMap::new();
    for row in &rows {
        let post = Post::from_row(row)?;
        let local_date: NaiveDate = row.try_get("local_date")?;
        let key = (post.posted_at, post.id.clone());
        keys.insert(post.id.clone(), key.clone());
        history.posts.insert(
            key,
            HistoryPost {
                post,
                local_date,
                realmojis: Vec::new(),
                comments: Vec::new(),
            },
        );
    }
    for reaction in realmojis {
        if let Some(post) = keys.get(&reaction.post_id).and_then(|k| history.posts.get_mut(k)) {
            post.realmojis.push(reaction);
        }
    }
    for comment in comments {
        if let Some(post) = keys.get(&comment.post_id).and_then(|k| history.posts.get_mut(k)) {
            post.comments.push(comment);
        }
    }
    Ok(history)
}

async fn load_post_engagement(
    db: &PgPool,
    post_id: &str,
) -> Result<(Vec<RealMoji>, Vec<Comment>), Error> {
    let realmojis = sqlx::query_as(&format!(
        "SELECT {REALMOJI_COLUMNS} FROM realmojis r \
         WHERE r.post_id = $1 AND r.replaced_at IS NULL AND r.deleted_at IS NULL"
    ))
    .bind(post_id)
    .fetch_all(db)
    .await?;
    let comments = sqlx::query_as(&format!(
        "SELECT {COMMENT_COLUMNS} FROM comments c WHERE c.post_id = $1 AND c.deleted_at IS NULL"
    ))
    .bind(post_id)
    .fetch_all(db)
    .await?;
    Ok((realmojis, comments))
}

/// sqlx は timestamptz をマイクロ秒で送る（DB の比較と同じ精度にそろえる）
fn micros(at: DateTime<Utc>) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(at.timestamp_micros()).unwrap_or(at)
}

fn active<'a>(users: &'a FastMap<String, Arc<User>>, id: &str) -> Option<&'a User> {
    users.get(id).map(|user| &**user).filter(|user| user.status == "active")
}

/// 選んだ投稿（最大51件）から、SQL 版と同じ形の応答を作る
fn respond(users: &FastMap<String, Arc<User>>, author_id: &str, page: Vec<HistoryPost>) -> GetMemoriesResponse {
    let mut response = GetMemoriesResponse::default();
    let Some(author) = active(users, author_id) else {
        return response;
    };
    response.has_more = page.len() > PAGE_SIZE;
    for post in page.into_iter().take(PAGE_SIZE) {
        let mut realmojis = post.realmojis;
        realmojis.sort_by(|a, b| (&b.created_at, &b.id).cmp(&(&a.created_at, &a.id)));
        let mut comments = post.comments;
        comments.sort_by(|a, b| (&a.created_at, &a.id).cmp(&(&b.created_at, &b.id)));
        response.items.push(MemoryPostResponse {
            create_post_response: crate::post_api::new_post_response(&post.post, author),
            realmojis: realmojis
                .iter()
                .filter_map(|r| {
                    active(users, &r.reactor_id)
                        .map(|user| crate::interaction_api::realmoji::new_real_moji_response(r, user))
                })
                .take(EMBED_LIMIT)
                .collect(),
            comments: comments
                .iter()
                .filter_map(|c| {
                    active(users, &c.author_id)
                        .map(|user| crate::interaction_api::comment::new_comment_response(c, user))
                })
                .take(EMBED_LIMIT)
                .collect(),
        });
    }
    response
}

impl OwnerState {
    /// 有効ならメモリで答える（無効なら None で、呼び出し側は SQL 版）。ページングの検査は呼び出し側で済ませる
    pub async fn memories_page(
        &self,
        user_id: &str,
        start: NaiveDate,
        end: NaiveDate,
        before_at: Option<DateTime<Utc>>,
        before_id: &str,
    ) -> Result<Option<GetMemoriesResponse>, Error> {
        if !*ENABLED {
            return Ok(None);
        }
        let before = before_at.map(|at| (micros(at), before_id.to_owned()));
        let cached = {
            let index = self.memories.lock().unwrap();
            index
                .authors
                .get(user_id)
                .map(|history| select(history, start, end, before.as_ref()))
                .ok_or((index.version(user_id), index.epoch))
        };
        let page = match cached {
            Ok(page) => page,
            Err((version, epoch)) => {
                // RSS が上限を超えていれば全履歴を読まず SQL 版へ（None）。保持済みの作者はそのままメモリで答える。
                // /proc の読みは lock の外で、メモリに無い作者の要求のときだけ
                if !rss_allows_store(resident_bytes(), *RSS_MAX_BYTES) {
                    return Ok(None);
                }
                let history = load_author(&self.db, user_id).await?;
                let page = select(&history, start, end, before.as_ref());
                let mut index = self.memories.lock().unwrap();
                if index.epoch == epoch
                    && index.version(user_id) == version
                    && !index.authors.contains_key(user_id)
                    && index.authors.len() < *MAX_AUTHORS
                {
                    index.insert(user_id, history);
                }
                page
            }
        };
        let inner = self.inner.read().unwrap();
        Ok(Some(respond(&inner.users, user_id, page)))
    }

    /// 初期化・読み直しの前後
    pub(super) fn memories_clear(&self) {
        self.memories.lock().unwrap().clear();
    }

    /// 作成した投稿（`record_created_post`）。期間の日付が分からなければ作者の分を捨てる
    pub(super) fn memories_post_created(&self, post: &Post, local_date: Option<NaiveDate>) {
        if !*ENABLED {
            return;
        }
        let mut index = self.memories.lock().unwrap();
        index.touch(&post.author_id);
        if !index.authors.contains_key(&post.author_id) {
            return;
        }
        let Some(local_date) = local_date else {
            return index.forget(&post.author_id);
        };
        if index.post_keys.contains_key(&post.id) {
            return;
        }
        let key = (post.posted_at, post.id.clone());
        index
            .post_keys
            .insert(post.id.clone(), (post.author_id.clone(), key.clone()));
        if let Some(history) = index.authors.get_mut(&post.author_id) {
            history.posts.insert(
                key,
                HistoryPost {
                    post: post.clone(),
                    local_date,
                    realmojis: Vec::new(),
                    comments: Vec::new(),
                },
            );
        }
    }

    /// 投稿の更新・削除（`after_post_write`）。まれなので作者の分を捨て、次の要求で読み直す
    pub(super) fn memories_post_changed(&self, author_id: &str) {
        if !*ENABLED {
            return;
        }
        let mut index = self.memories.lock().unwrap();
        index.touch(author_id);
        index.forget(author_id);
    }

    /// 作成したコメント（`record_comment` でメモリへ入れたもの）
    pub(super) fn memories_comment_added(&self, author: Option<&str>, comment: &Comment) {
        if !*ENABLED {
            return;
        }
        let mut index = self.memories.lock().unwrap();
        let Some(author) = index.author_of(author, &comment.post_id) else {
            return;
        };
        index.touch(&author);
        if !index.authors.contains_key(&author) {
            return;
        }
        match index.post_mut(&comment.post_id) {
            Some(post) => {
                if !post.comments.iter().any(|c| c.id == comment.id) {
                    post.comments.push(comment.clone());
                }
            }
            None => index.forget(&author),
        }
    }

    /// 作成した RealMoji（`record_realmoji` と同じ置き換え：同じ人の前のものを外し、より新しいものがあれば入れない）
    pub(super) fn memories_realmoji_added(&self, author: Option<&str>, reaction: &RealMoji) {
        if !*ENABLED {
            return;
        }
        let mut index = self.memories.lock().unwrap();
        let Some(author) = index.author_of(author, &reaction.post_id) else {
            return;
        };
        index.touch(&author);
        if !index.authors.contains_key(&author) {
            return;
        }
        match index.post_mut(&reaction.post_id) {
            Some(post) => {
                let newer = post.realmojis.iter().any(|r| {
                    r.reactor_id == reaction.reactor_id
                        && (r.created_at, r.id.as_str()) >= (reaction.created_at, reaction.id.as_str())
                });
                if !newer {
                    post.realmojis.retain(|r| r.reactor_id != reaction.reactor_id);
                    post.realmojis.push(reaction.clone());
                }
            }
            None => index.forget(&author),
        }
    }

    /// コメント・RealMoji の削除や、メモリに無い投稿への作成の後（`refresh_engagement`）。投稿1件の反応を DB から読み直す。
    /// 同じ投稿の読み直しどうしは `engagement_refresh` の分割ロックで順に行う。
    pub(super) async fn memories_refresh_engagement(&self, post_id: &str, known_author: Option<&str>) {
        if !*ENABLED {
            return;
        }
        let _guard = self.engagement_refresh[pair_shard(post_id, "")].lock().await;
        let author = {
            let mut index = self.memories.lock().unwrap();
            let Some(author) = index.author_of(known_author, post_id) else {
                return;
            };
            index.touch(&author);
            if !index.authors.contains_key(&author) {
                return;
            }
            author
        };
        let loaded = load_post_engagement(&self.db, post_id).await;
        let mut index = self.memories.lock().unwrap();
        index.touch(&author);
        match loaded {
            Ok((realmojis, comments)) => match index.post_mut(post_id) {
                Some(post) => {
                    post.realmojis = realmojis;
                    post.comments = comments;
                }
                None => index.forget(&author),
            },
            Err(err) => {
                logger::error("memories engagement refresh failed", &err);
                index.forget(&author);
            }
        }
    }
}

#[cfg(test)]
mod tests;
