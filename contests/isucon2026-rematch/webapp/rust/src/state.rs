//! ccarch-N6：状態の持ち主。1つのプロセスが全地域の書き込みを受けるとき、
//! セッション・利用者・有効な投稿期間をメモリに持ち、読み取りを DB 往復なしで返す。
//!
//! 一致の取り決め：
//! - 書き込みは DB のトランザクションをコミットした後、応答の前に `refresh_*` で DB から読み直してメモリへ入れる。
//!   読み直しは種類ごとの非同期ロックの下で「読む→入れる」を行うので、後から始まった読み直しが必ず新しい状態を入れる。
//! - 読み直しに失敗したらメモリを使うのをやめ（`disabled`）、以後は従来どおり DB から読む。
//! - 初期化（`/api/initialize`）は DB を戻した後に全体を読み直す。再起動後は起動時に DB から読む。
//! - 有効にするのは `ISUREAL_STATE_OWNER=1` かつ1プロセスで3地域を持つときだけ（他のプロセスが同じ表を書かない）。

use std::collections::{BTreeMap, HashMap, HashSet};

/// 状態のマップの高速なハッシュ（標準の SipHash は perf で全 CPU の約0.7%）。キーは内部の ID で、外部からの衝突攻撃の対象ではない。
pub(crate) use crate::fast_map::{FastMap, FastSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as SyncMutex};

use chrono::{DateTime, NaiveDate, Utc};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use tokio::sync::{Mutex, OnceCell, RwLock as AsyncRwLock, watch};

use crate::api_error::Error;
use crate::logger;
use crate::post_model::{Post, PostPermissions, PostWithAuthor, SharedSet, ViewerContext};
use crate::posting_window::PostingWindow;
use crate::user::User;

pub(crate) mod replication;
mod relationship_ack;
mod feed_rank;
mod sessions;
mod load;
use load::*;
pub mod sync;

static OWNER: OnceCell<Arc<OwnerState>> = OnceCell::const_new();

/// 有効で使える持ち主の状態（無効化された後は None）
pub fn owner() -> Option<&'static Arc<OwnerState>> {
    OWNER
        .get()
        .filter(|state| !state.disabled.load(Ordering::Acquire))
}


pub async fn enable(db: &PgPool) -> Result<&'static Arc<OwnerState>, Error> {
    OWNER
        .get_or_try_init(|| async {
            let state = Arc::new(OwnerState::load(db.clone()).await?);
            state.spawn_image_index_build();
            Ok(state)
        })
        .await
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct CachedSession {
    user_id: String,
    created_at: DateTime<Utc>,
}

const IMAGE_AUTHORIZATION_CACHE_LIMIT: usize = 200_000;

pub(crate) use crate::image_authorization::ImageAuthorization;

#[derive(Default)]
struct ImageAuthorizationCache {
    generation: u64,
    entries: FastMap<String, ImageAuthorization>,
}

impl ImageAuthorizationCache {
    fn lookup(
        &self,
        image_id: &str,
        users: &FastMap<String, Arc<User>>,
    ) -> (u64, Option<ImageAuthorization>) {
        let authorization = self
            .entries
            .get(image_id)
            .filter(|authorization| {
                users
                    .get(&authorization.owner_user_id)
                    .is_some_and(|user| user.status == "active")
            })
            .cloned();
        (self.generation, authorization)
    }

    fn invalidate(&mut self) {
        self.entries.clear();
        self.generation = self.generation.wrapping_add(1);
    }

    /// 見えなくなった画像だけを外す。世代は進めるので、外す前に始まった SQL の古い「見える」は入らない。
    fn forget<I: IntoIterator<Item = String>>(&mut self, image_ids: I) {
        for image_id in image_ids {
            self.entries.remove(&image_id);
        }
        self.generation = self.generation.wrapping_add(1);
    }

    fn insert(&mut self, generation: u64, image_id: &str, authorization: ImageAuthorization) {
        if generation != self.generation {
            return;
        }
        if self.entries.len() >= IMAGE_AUTHORIZATION_CACHE_LIMIT {
            self.invalidate();
        }
        self.entries.insert(image_id.to_owned(), authorization);
    }
}

/// 利用者名 → 利用者 ID と、検索用に正規化済みの利用者名・表示名（`normalize_search_text`。ASCII では小文字化と同じ）。
/// 利用者の読み込み・読み直しで作り直すので、表示名の変更も反映される。
#[derive(Clone, Serialize, Deserialize)]
struct UsernameEntry {
    id: String,
    username_key: Box<str>,
    display_key: Box<str>,
}

impl UsernameEntry {
    fn new(user: &User) -> Self {
        Self {
            id: user.id.clone(),
            username_key: crate::search_text::normalize_search_text(&user.username).into(),
            display_key: crate::search_text::normalize_search_text(&user.display_name).into(),
        }
    }

    fn matches(&self, query: &str) -> bool {
        self.username_key.contains(query) || self.display_key.contains(query)
    }
}

/// E530（E526 の asia1：検索 4,781 回のうち 79% が同じ検索語の繰り返し。1 回ごとに約 7,000 人を部分一致で走査し、
/// 最終盤の perf で search_users と部分一致が合わせて 1〜1.5%）：検索語ごとに一致した（利用者名, ID）を覚える。
/// 閲覧者ごとの除外（本人・ブロック・退会）とカーソルは要求ごとに当てる
type SearchHits = Arc<[(Box<str>, String)]>;
type TrigramIndex = FastMap<[u8; 3], Vec<Box<str>>>;

#[derive(Default)]
struct SearchCache {
    hits: std::sync::Mutex<FastMap<String, SearchHits>>,
    // K7（E586）：正規化済みの利用者名・表示名の 3 バイト片 → 利用者名。初出の検索語で約 7,000 人を全走査する代わりに、
    // 検索語の片のうち候補の少ないものから絞り、`matches` で確かめる（部分一致なら検索語の全ての片が名前に含まれるので
    // 取りこぼしは無い）。片の表は要求時に by_username から作り、apply では追加だけする（古い候補は matches で落ちる）
    grams: std::sync::Mutex<Option<TrigramIndex>>,
}

fn push_grams(key: &str, username: &str, index: &mut FastMap<[u8; 3], Vec<Box<str>>>) {
    for window in key.as_bytes().windows(3) {
        let gram = [window[0], window[1], window[2]];
        let names = index.entry(gram).or_default();
        if names.last().is_none_or(|last| last.as_ref() != username) {
            names.push(username.into());
        }
    }
}

impl SearchCache {
    const MAX_QUERIES: usize = 8192;

    /// 検索語の片のうち候補の最も少ない片の利用者名（3 バイト未満の検索語なら None＝全走査）
    fn candidates(
        &self,
        by_username: &BTreeMap<String, UsernameEntry>,
        query: &str,
    ) -> Option<Vec<Box<str>>> {
        if query.len() < 3 {
            return None;
        }
        let mut grams = self.grams.lock().unwrap();
        let index = grams.get_or_insert_with(|| {
            let mut index: FastMap<[u8; 3], Vec<Box<str>>> = FastMap::default();
            for (username, entry) in by_username {
                push_grams(&entry.username_key, username, &mut index);
                push_grams(&entry.display_key, username, &mut index);
            }
            index
        });
        let mut best: Option<&Vec<Box<str>>> = None;
        for window in query.as_bytes().windows(3) {
            let gram = [window[0], window[1], window[2]];
            match index.get(&gram) {
                None => return Some(Vec::new()),
                Some(names) => {
                    if best.is_none_or(|current| names.len() < current.len()) {
                        best = Some(names);
                    }
                }
            }
        }
        Some(best.cloned().unwrap_or_default())
    }

    fn hits(&self, by_username: &BTreeMap<String, UsernameEntry>, query: &str) -> SearchHits {
        if let Some(hits) = self.hits.lock().unwrap().get(query) {
            return hits.clone();
        }
        let hits: SearchHits = match self.candidates(by_username, query) {
            Some(names) => {
                let mut found: Vec<(Box<str>, String)> = names
                    .iter()
                    .filter_map(|name| {
                        by_username
                            .get_key_value(name.as_ref())
                            .filter(|(_, entry)| entry.matches(query))
                            .map(|(username, entry)| (username.as_str().into(), entry.id.clone()))
                    })
                    .collect();
                found.sort_by(|a, b| a.0.cmp(&b.0));
                found.dedup_by(|a, b| a.0 == b.0);
                found.into()
            }
            None => by_username
                .iter()
                .filter(|(_, entry)| entry.matches(query))
                .map(|(username, entry)| (username.as_str().into(), entry.id.clone()))
                .collect(),
        };
        let mut cache = self.hits.lock().unwrap();
        if cache.len() >= Self::MAX_QUERIES {
            cache.clear();
        }
        cache.insert(query.to_owned(), hits.clone());
        hits
    }

    /// E556（E549 の asia1：検索 5,208 回・検索語 1,134 種に対し、登録 2,009 件とプロフィール・表示名の更新のたびに
    /// 全部を消していたので、ほぼ毎回全員を走査していた。最終盤の perf で部分一致と BTreeMap の走査が約 2.7%）：
    /// 利用者名 `username` の項目が `entry` になったことを、覚えている検索語の結果へ差分で当てる（並びは利用者名の順のまま）
    fn apply(&self, username: &str, entry: &UsernameEntry) {
        if let Some(index) = self.grams.lock().unwrap().as_mut() {
            push_grams(&entry.username_key, username, index);
            push_grams(&entry.display_key, username, index);
        }
        let mut cache = self.hits.lock().unwrap();
        for (query, hits) in cache.iter_mut() {
            let at = hits.binary_search_by(|(name, _)| name.as_ref().cmp(username));
            let wanted = entry.matches(query);
            let updated: Option<Vec<(Box<str>, String)>> = match (at, wanted) {
                (Ok(i), true) if hits[i].1 == entry.id => None,
                (Ok(i), true) => {
                    let mut next = hits.to_vec();
                    next[i].1 = entry.id.clone();
                    Some(next)
                }
                (Ok(i), false) => {
                    let mut next = hits.to_vec();
                    next.remove(i);
                    Some(next)
                }
                (Err(i), true) => {
                    let mut next = Vec::with_capacity(hits.len() + 1);
                    next.extend_from_slice(&hits[..i]);
                    next.push((username.into(), entry.id.clone()));
                    next.extend_from_slice(&hits[i..]);
                    Some(next)
                }
                (Err(_), false) => None,
            };
            if let Some(next) = updated {
                *hits = next.into();
            }
        }
    }
}

#[cfg(test)]
mod search_cache_tests;

impl Clone for SearchCache {
    fn clone(&self) -> Self {
        Self::default()
    }
}


#[derive(Clone, Default, Serialize, Deserialize)]
struct Inner {
    #[serde(default)]
    session_generation: Option<String>,
    #[serde(default)]
    session_authorities: FastMap<String, String>,
    // 全利用者（退会済みを含む）。image_key は設定済み
    users: FastMap<String, Arc<User>>,
    // 有効なセッション：token_hash → 利用者
    sessions: FastMap<String, CachedSession>,
    // 利用者 → 有効なセッションの token_hash
    sessions_by_user: FastMap<String, FastSet<String>>,
    // 地域 → 有効な投稿期間
    windows: FastMap<String, PostingWindow>,
    // 利用者名 → 利用者 ID（利用者名は変わらない）。検索の (username, id) 順にも使う（利用者名は一意）
    by_username: BTreeMap<String, UsernameEntry>,
    // E530：検索語 → 一致した（利用者名, ID）の並び（利用者名の順）。by_username を書き換えたら消す。写真には載せない
    #[serde(skip)]
    search_cache: SearchCache,
    // （投稿者, 期間の日付）→（有効な投稿数, 削除済みの投稿数）。追跡中の日付だけ持つ
    #[serde(with = "replication::counts_wire")]
    day_counts: FastMap<(String, NaiveDate), (i64, i64)>,
    // 件数を持っている日付（有効な期間の日付と、走行中に始まった期間の日付）
    tracked_dates: FastSet<NaiveDate>,
    // 段階(2b)：友達（双方向）・ブロック（どちら向きでも）・有効な期間の削除されていない投稿
    friends: FastMap<String, SharedSet>,
    blocks: FastMap<String, SharedSet>,
    // フォロー（向きあり）：フォローする人 → フォローしている相手。following フィードの対象
    follows: FastMap<String, HashSet<String>>,
    posts: FastMap<String, Post>,
    posts_by_author: FastMap<String, HashSet<String>>,
    // Derived locally, including after a snapshot; never sent on the wire.
    #[serde(skip)]
    public_posts: public_feed::Index,
    // 段階(2f)：有効な期間の投稿の画像 ID → 投稿 ID
    post_by_image: FastMap<String, String>,
    // プロフィール画像 ID → 利用者 ID（画像 API の可否をメモリで答える。利用者の読み直しで更新）
    profile_by_image: FastMap<String, String>,
    // 段階(2g)：有効な期間ごとの通知（利用者 → 通知 ID）。開始のトランザクションの INSERT ... RETURNING から入れる
    notifications: FastMap<String, FastMap<String, String>>,
    // 段階(2d)：有効な期間の投稿ごとの、現在の RealMoji とコメントの作者（状態は読むときに確かめる）
    engagers: FastMap<String, HashSet<String>>,
    // 段階(2h)：有効な期間の投稿ごとの、削除されていないコメントと現在の RealMoji（作者の状態は読むときに確かめる）
    comments: FastMap<String, Vec<crate::comment_model::Comment>>,
    realmojis: FastMap<String, Vec<crate::realmoji::RealMoji>>,
    // ccarch-N17：読み直しで DB に有効な行が無かった投稿（削除・期間の終了）。作成時の書いた値での反映が、
    // 先に走った削除の読み直しを上書きして消えた投稿を戻さないようにする
    gone_posts: FastSet<String>,
    // 延長戦 14：走行中（初期化の後）に投稿の作成・削除で件数が変わった作者。欧米の複製は、手元の PG の初期データで
    // Memories・export を返すので、ここに入った作者の要求は地域内で返さず持ち主へ中継する（初期データと食い違うため）
    #[serde(default)]
    run_authors: FastSet<String>,
    // 走行中に登録した利用者（持ち主のメモリだけ。複製へは送らない）。PATCH /api/me・最初のプロフィール画像が本人の地域の複製だけを待てる
    #[serde(skip)]
    registered_in_run: FastSet<String>,
    // E504：走行中（初期化の後）に RealMoji・コメントの一覧を書き換えた投稿。期間の刈り込みでは消さない。欧米の複製は、
    // ここに無い投稿の RealMoji を手元の PG の初期データで判定し、ここにある投稿は `realmojis` の今の一覧で判定する
    #[serde(default)]
    run_engaged: FastSet<String>,
}

pub struct OwnerState {
    db: PgPool,
    // M0：待たされたときだけ state_read_wait・state_write_wait に記録する（戻り値の型は std の RwLock と同じ）
    inner: crate::timed_lock::TimedRwLock<Inner>,
    // Separate from Inner so reload cannot reset the generation of in-flight SQL.
    image_authorizations: SyncMutex<ImageAuthorizationCache>,
    users_refresh: AsyncRwLock<()>,
    sessions_refresh: AsyncRwLock<()>,
    windows_refresh: Mutex<()>,
    counts_refresh: AsyncRwLock<()>,
    // 全体の読み直し（排他）と組ごとの読み直し（共有）の間の順序
    graph_refresh: AsyncRwLock<()>,
    // 同じ2人の読み直しどうしの順序（組のハッシュで分ける）
    pair_refresh: Vec<Mutex<()>>,
    posts_refresh: AsyncRwLock<()>,
    // 利用者・セッション・件数・投稿の読み直しで、同じキーどうしの順序（キーのハッシュで分ける）。
    // 種類ごとの RwLock は、全体の読み直し・期間の読み直し（書き）と個別の読み直し（読み）の間の順序
    key_refresh: Vec<Mutex<()>>,
    // セッションの読み直し・ログイン・ログアウトの、同じ利用者どうしの順序。key_refresh と分け、DB を待つ利用者・件数・投稿の
    // 読み直しと shard を取り合わないようにする（最終盤の login_state_lock 平均 35〜86ms・最大 3.2 秒）
    session_refresh: Vec<Mutex<()>>,
    engagement_refresh: Vec<Mutex<()>>,
    window_version: watch::Sender<u64>,
    // ccarch-N8：地域ごとの期間の門。開始のコミットは書き、投稿のコミットは読みで持つ
    window_gates: HashMap<String, tokio::sync::RwLock<()>>,
    disabled: AtomicBool,
    // T05：作者ごとの Memories の写し（state/memories.rs）。Inner のロックの中から取ることはあるが、逆の順では取らない
    memories: SyncMutex<memories::MemoryIndex>,
    // architect-cc 11：画像の可否の索引（state/image_index.rs）。Inner のロックの中から取ることはあるが、逆の順では取らない
    image_index: SyncMutex<image_index::ImageIndex>,
    replication: Option<Arc<crate::replica::Journal>>,
}

fn add_edge(map: &mut FastMap<String, SharedSet>, a: &str, b: &str) {
    map.entry(a.to_owned()).or_default().insert(b.to_owned());
    map.entry(b.to_owned()).or_default().insert(a.to_owned());
}

/// 向きのある辺（フォロー）を有無に合わせる
fn set_follow(map: &mut FastMap<String, HashSet<String>>, from: &str, to: &str, present: bool) {
    if present {
        map.entry(from.to_owned())
            .or_default()
            .insert(to.to_owned());
    } else if let Some(set) = map.get_mut(from) {
        set.remove(to);
        if set.is_empty() {
            map.remove(from);
        }
    }
}

/// 2人の間の辺を有無に合わせる（両側の集合）
fn set_edge(map: &mut FastMap<String, SharedSet>, a: &str, b: &str, present: bool) {
    if present {
        add_edge(map, a, b);
        return;
    }
    for (from, to) in [(a, b), (b, a)] {
        if let Some(set) = map.get_mut(from) {
            set.remove(to);
            if set.is_empty() {
                map.remove(from);
            }
        }
    }
}

const PAIR_SHARDS: usize = 64;
const KEY_SHARDS: usize = 256;

fn key_shard(kind: &str, key: &str) -> usize {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (kind, key).hash(&mut hasher);
    (hasher.finish() % KEY_SHARDS as u64) as usize
}

fn pair_shard(low: &str, high: &str) -> usize {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    (low, high).hash(&mut hasher);
    (hasher.finish() % PAIR_SHARDS as u64) as usize
}

fn insert_post(inner: &mut Inner, post: Post) {
    if let Some(old) = inner.posts.get(&post.id) {
        inner.public_posts.remove(old);
    }
    inner.public_posts.insert(&post);
    inner.run_authors.insert(post.author_id.clone());
    inner
        .post_by_image
        .insert(post.image_id.clone(), post.id.clone());
    inner
        .posts_by_author
        .entry(post.author_id.clone())
        .or_default()
        .insert(post.id.clone());
    inner.posts.insert(post.id.clone(), post);
}

fn remove_post(inner: &mut Inner, post_id: &str) {
    if let Some(post) = inner.posts.remove(post_id) {
        inner.public_posts.remove(&post);
        inner.post_by_image.remove(&post.image_id);
        if let Some(ids) = inner.posts_by_author.get_mut(&post.author_id) {
            ids.remove(post_id);
        }
    }
}

/// `refresh_windows`：DB から読み直した有効な期間（`loaded`）でメモリの期間を差し替え、終わった期間の投稿と通知の表を外す。
/// 期間は前にしか進まない。読み込みの後に開始（`open_window`）が入れた新しい期間を、古い読み込み結果で上書きしない
/// （地域ごとに開始時刻が新しい方を残す）。通知の表は差し替えた後の有効な期間の分だけ残す
fn merge_loaded_windows(inner: &mut Inner, loaded: FastMap<String, PostingWindow>) {
    let mut merged = loaded;
    for (region, current) in &inner.windows {
        let newer = merged
            .get(region)
            .is_none_or(|loaded| loaded.starts_at < current.starts_at);
        if newer && current.ended_at.is_none() {
            merged.insert(region.clone(), current.clone());
        }
    }
    inner.windows = merged;
    // 終わった期間の投稿をフィードの候補から外す
    let active: HashSet<String> = inner.windows.values().map(|w| w.id.clone()).collect();
    let ended: Vec<String> = inner
        .posts
        .values()
        .filter(|post| !active.contains(&post.posting_window_id))
        .map(|post| post.id.clone())
        .collect();
    for id in ended {
        remove_post(inner, &id);
        inner.engagers.remove(&id);
        inner.comments.remove(&id);
        inner.realmojis.remove(&id);
    }
    inner
        .notifications
        .retain(|window_id, _| active.contains(window_id));
}

impl OwnerState {
    pub async fn load(db: PgPool) -> Result<OwnerState, Error> {
        crate::regional_session::init_owner().await?;
        let inner = load_inner(&db).await?;
        let mut state = Self::from_inner(db, inner);
        state.replication = crate::replica::Journal::from_env()?.map(Arc::new);
        Ok(state)
    }

    fn from_inner(db: PgPool, mut inner: Inner) -> OwnerState {
        inner.public_posts.rebuild(&inner.posts);
        OwnerState {
            db,
            inner: crate::timed_lock::TimedRwLock::new(
                inner,
                &crate::phase::STATE_READ_WAIT,
                &crate::phase::STATE_WRITE_WAIT,
            ),
            image_authorizations: SyncMutex::new(ImageAuthorizationCache::default()),
            users_refresh: AsyncRwLock::new(()),
            sessions_refresh: AsyncRwLock::new(()),
            windows_refresh: Mutex::new(()),
            counts_refresh: AsyncRwLock::new(()),
            graph_refresh: AsyncRwLock::new(()),
            pair_refresh: (0..PAIR_SHARDS).map(|_| Mutex::new(())).collect(),
            posts_refresh: AsyncRwLock::new(()),
            key_refresh: (0..KEY_SHARDS).map(|_| Mutex::new(())).collect(),
            session_refresh: (0..KEY_SHARDS).map(|_| Mutex::new(())).collect(),
            engagement_refresh: (0..PAIR_SHARDS).map(|_| Mutex::new(())).collect(),
            window_version: watch::channel(0).0,
            window_gates: ["asia", "europe", "america"]
                .into_iter()
                .map(|region| (region.to_owned(), tokio::sync::RwLock::new(())))
                .collect(),
            disabled: AtomicBool::new(false),
            memories: SyncMutex::new(memories::MemoryIndex::default()),
            image_index: SyncMutex::new(image_index::ImageIndex::default()),
            replication: None,
        }
    }

    fn disable(&self, what: &str, err: &Error) {
        logger::error(&format!("state owner disabled after failed {what}"), err);
        self.disabled.store(true, Ordering::Release);
        if let Some(journal) = &self.replication {
            journal.disable();
        }
        self.window_version.send_modify(|version| *version += 1);
    }

    /// 初期化の後に全体を読み直す
    pub async fn reload(&self) {
        self.invalidate_image_authorizations();
        self.memories_clear();
        self.image_index_clear();
        let _users = self.users_refresh.write().await;
        let _sessions = self.sessions_refresh.write().await;
        let _windows = self.windows_refresh.lock().await;
        let _counts = self.counts_refresh.write().await;
        let _graph = self.graph_refresh.write().await;
        let _posts = self.posts_refresh.write().await;
        // I3：初期化で PG のセッションは初期データに戻ったので、ログも空にする（ログイン・ログアウトは sessions_refresh で止まっている）
        if let Some(log) = crate::session_log::log()
            && let Err(err) = log.truncate()
        {
            return self.disable("session log truncate", &Error::from(anyhow::Error::from(err)));
        }
        if let Err(err) = crate::regional_session::reset_owner_generation().await {
            return self.disable("session generation reset", &err);
        }
        match load_inner(&self.db).await {
            Ok(inner) => {
                let mut current = self.inner.write().unwrap();
                *current = inner;
                if let Some(journal) = &self.replication {
                    journal.reset();
                }
                drop(current);
                // 読み直しの間に古い DB から読んだ作者の写しが入っていても捨てる
                self.memories_clear();
                // 読み直しに成功したら（以前に無効化されていても）再び使う
                self.disabled.store(false, Ordering::Release);
                // 画像の索引は新しい DB から背景で作り直す（読み終わるまでは SQL）
                if let Some(state) = OWNER.get() {
                    state.spawn_image_index_build();
                }
                self.window_version.send_modify(|version| *version += 1);
            }
            Err(err) => self.disable("reload", &err),
        }
    }





    /// census（最終盤のメモリの圧迫、main の依頼）：持ち主のメモリの主な集まりの件数。Inner を読んでから
    /// キャッシュの lock を取る（Inner → cache の順）
    pub fn census(&self) -> String {
        let counts = {
            let inner = self.inner.read().unwrap();
            format!(
                "users={} sessions={} posts={} comments={} realmojis={} notifications={} gone_posts={} run_authors={}",
                inner.users.len(),
                inner.sessions.len(),
                inner.posts.len(),
                inner.comments.values().map(Vec::len).sum::<usize>(),
                inner.realmojis.values().map(Vec::len).sum::<usize>(),
                inner.notifications.values().map(FastMap::len).sum::<usize>(),
                inner.gone_posts.len(),
                inner.run_authors.len(),
            )
        };
        let image_auth = self.image_authorizations.lock().unwrap().entries.len();
        let (index_images, index_posts, index_bytes) = {
            let index = self.image_index.lock().unwrap();
            let (images, posts) = index.census();
            (images, posts, index.approx_bytes())
        };
        let journal = self.replication.as_ref().map_or(0, |journal| journal.len());
        format!(
            "{counts} image_auth={image_auth} image_index={index_images}/{index_posts}/{}MB journal={journal}",
            index_bytes >> 20
        )
    }

    /// `get_user` と同じ（アクティブな利用者だけ）
    /// 延長戦 14：走行中に投稿の作成・削除があった作者か（欧米の複製が Memories・export を地域内で返してよいかの判定）
    /// 延長戦 15a：読み直しで「有効な行が無い」と記録した投稿か（削除・期間外。欧米の複製が初期の投稿の画像を
    /// 手元で返さない条件。期間外の投稿も含むので、返さない側に倒れる）
    pub fn is_gone_post(&self, post_id: &str) -> bool {
        self.inner.read().unwrap().gone_posts.contains(post_id)
    }

    /// `ids` のどれかが `is_gone_post` か。ロックは 1 回で、ID の文字列は確保しない（pack の Memories・export 用）
    pub fn any_gone_post_id(&self, ids: impl IntoIterator<Item = u128>) -> bool {
        let inner = self.inner.read().unwrap();
        if inner.gone_posts.is_empty() {
            return false;
        }
        let mut buffer = uuid::Uuid::encode_buffer();
        ids.into_iter().any(|id| {
            let text = uuid::Uuid::from_u128(id).hyphenated().encode_lower(&mut buffer);
            inner.gone_posts.contains(&*text)
        })
    }

    /// 延長戦 15：[start, end) に走行の日付（追跡中の日付）が入るか。走行中の投稿はこの日付にしか載らない
    pub fn run_dates_overlap(&self, start: NaiveDate, end: NaiveDate) -> bool {
        self.inner
            .read()
            .unwrap()
            .tracked_dates
            .iter()
            .any(|date| *date >= start && *date < end)
    }


    pub fn changed_in_run(&self, user_id: &str) -> bool {
        self.inner.read().unwrap().run_authors.contains(user_id)
    }

    /// E504：初期データで現在の RealMoji（`reactor_id` の `image_id`）が、走行中も現在のままか。走行中に一覧を書き換えた
    /// 投稿なら今の一覧にあるときだけ true（期間外の投稿の読み直しは空の一覧になるので、返さない側に倒れる）
    pub fn initial_realmoji_current(
        &self,
        post_id: &str,
        reactor_id: &str,
        image_id: &str,
    ) -> bool {
        let inner = self.inner.read().unwrap();
        !inner.run_engaged.contains(post_id)
            || inner.realmojis.get(post_id).is_some_and(|list| {
                list.iter()
                    .any(|r| r.reactor_id == reactor_id && r.image_id == image_id)
            })
    }

    pub fn user(&self, user_id: &str) -> Option<User> {
        self.user_arc(user_id).map(|user| User::clone(&user))
    }

    /// `user` と同じ判定で、複製せず共有で返す（要求ごとの String 8 本の複製を省く）
    pub fn user_arc(&self, user_id: &str) -> Option<Arc<User>> {
        let inner = self.inner.read().unwrap();
        inner
            .users
            .get(user_id)
            .filter(|user| user.status == "active")
            .cloned()
    }

    /// Profile visibility uses the same symmetric friendship/block sets as feeds.
    pub fn profile_relationship(&self, viewer: &str, target: &str) -> (bool, bool) {
        let inner = self.inner.read().unwrap();
        (
            inner
                .blocks
                .get(viewer)
                .is_some_and(|ids| ids.contains(target)),
            inner
                .friends
                .get(viewer)
                .is_some_and(|ids| ids.contains(target)),
        )
    }

    pub(crate) fn image_authorization(&self, image_id: &str) -> (u64, Option<ImageAuthorization>) {
        if self.disabled.load(Ordering::Acquire) {
            return (self.image_authorizations.lock().unwrap().generation, None);
        }
        // Lock order is Inner -> cache. Invalidations release the cache lock
        // before waiting for database/Inner locks, and no lock spans an await.
        let inner = self.inner.read().unwrap();
        self.image_authorizations
            .lock()
            .unwrap()
            .lookup(image_id, &inner.users)
    }

    pub(crate) fn remember_image_authorization(
        &self,
        generation: u64,
        image_id: &str,
        authorization: ImageAuthorization,
    ) {
        if !self.disabled.load(Ordering::Acquire) {
            self.image_authorizations
                .lock()
                .unwrap()
                .insert(generation, image_id, authorization);
        }
    }

    fn invalidate_image_authorizations(&self) {
        self.image_authorizations.lock().unwrap().invalidate();
    }

    /// 可否キャッシュは「見える」だけを持つ。作成・登録・名前の変更・ログインでは見えなくならないので消さない（architect-cc 11a）。
    /// 見えなくなる出来事（投稿の削除、RealMoji の差し替え・削除、プロフィール画像の変更、退会）だけで外す。
    fn forget_image_authorizations<I: IntoIterator<Item = String>>(&self, image_ids: I) {
        self.image_authorizations.lock().unwrap().forget(image_ids);
    }

    pub fn active_window(&self, region: &str) -> Option<PostingWindow> {
        self.inner.read().unwrap().windows.get(region).cloned()
    }

    /// 地域の期間の門（ccarch-N8）。未知の地域なら None
    pub fn window_gate(&self, region: &str) -> Option<&tokio::sync::RwLock<()>> {
        self.window_gates.get(region)
    }

    pub fn subscribe_windows(&self) -> watch::Receiver<u64> {
        self.window_version.subscribe()
    }

    /// 利用者の行を DB から読み直す（コミットの後・応答の前に呼ぶ）
    pub async fn refresh_user(&self, user_id: &str) {
        let _all = self.users_refresh.read().await;
        let _guard = self.key_refresh[key_shard("user", user_id)].lock().await;
        let row: Result<Option<User>, sqlx::Error> = sqlx::query_as(&crate::user::SELECT_USER_SQL)
        .bind(user_id)
        .fetch_optional(&self.db)
        .await;
        let user = match row {
            Ok(Some(mut user)) => match user.set_image_key() {
                Ok(()) => Some(user),
                Err(err) => return self.disable("refresh_user", &err),
            },
            Ok(None) => None,
            Err(err) => return self.disable("refresh_user", &err.into()),
        };
        self.apply_user(user_id, user);
    }

    /// E518：登録の commit 後に、INSERT … RETURNING で受け取った行をそのまま当てる（読み直しの SELECT を省く）。
    /// 新しい利用者の行は登録の応答（secret key）を返すまで他の書き込みが無いので、読み直しと同じ内容になる。
    /// 同じ利用者の読み直しとは `refresh_user` と同じロックで直列にする
    pub async fn record_registered_user(&self, user: User) {
        let _all = self.users_refresh.read().await;
        let _guard = self.key_refresh[key_shard("user", &user.id)].lock().await;
        let user_id = user.id.clone();
        self.inner.write().unwrap().registered_in_run.insert(user_id.clone());
        self.apply_user(&user_id, Some(user));
    }

    pub fn registered_in_run(&self, user_id: &str) -> bool {
        self.inner.read().unwrap().registered_in_run.contains(user_id)
    }

    fn apply_user(&self, user_id: &str, user: Option<User>) {
        let mut inner = self.inner.write().unwrap();
        // 見えなくなる変化だけ可否キャッシュから外す（Inner -> cache の順でロックする）。
        // 状態・鍵の変化（退会など）は、その利用者の投稿への他人の RealMoji も見えなくなるので全消去。
        let previous = inner.users.get(user_id);
        let status_or_key_changed = match (previous, user.as_ref()) {
            (Some(old), Some(new)) => {
                old.status != new.status || old.secret_key_hash != new.secret_key_hash
            }
            (Some(_), None) => true,
            (None, Some(new)) => new.status != "active",
            (None, None) => true,
        };
        if status_or_key_changed {
            self.invalidate_image_authorizations();
        } else if let Some(old_image) = previous.and_then(|old| old.profile_image_id.clone())
            && user
                .as_ref()
                .and_then(|new| new.profile_image_id.as_deref())
                != Some(old_image.as_str())
        {
            self.forget_image_authorizations([old_image]);
        }
        if let Some(old) = inner
            .users
            .get(user_id)
            .and_then(|old| old.profile_image_id.clone())
        {
            inner.profile_by_image.remove(&old);
        }
        if let Some(image_id) = user.as_ref().and_then(|user| user.profile_image_id.clone()) {
            inner.profile_by_image.insert(image_id, user_id.to_owned());
        }
        match user {
            Some(user) => {
                // 表示名の変更も検索の正規化済みの名前へ反映する（利用者名は変わらない）
                let entry = UsernameEntry::new(&user);
                let unchanged = inner.by_username.get(&user.username).is_some_and(|old| {
                    old.id == entry.id
                        && old.username_key == entry.username_key
                        && old.display_key == entry.display_key
                });
                // E556：名前・表示名が変わらない更新（プロフィール画像など）では検索の覚えに触れず、変わったら差分で当てる
                if !unchanged {
                    inner.search_cache.apply(&user.username, &entry);
                }
                inner.by_username.insert(user.username.clone(), entry);
                inner.users.insert(user_id.to_owned(), Arc::new(user));
            }
            None => {
                inner.users.remove(user_id);
            }
        }
        self.publish(|| replication::Change::user(&inner, user_id));
    }






    /// 開始のコミット直後に、その地域の有効な期間をメモリで差し替えて待機中の SSE を起こす（DB を読まない）。
    /// 地域の門（書き）の下で呼ぶ。件数・終わった期間の投稿などは門を放した後の `refresh_windows` で揃える。
    pub fn set_active_window(&self, window: PostingWindow) {
        crate::admission::mark_window_open(&window.region, window.local_date);
        crate::qtrace::window_opened(&window.id, &window.region);
        let mut inner = self.inner.write().unwrap();
        inner.windows.insert(window.region.clone(), window.clone());
        self.publish(|| replication::Change::Window(window));
        self.window_version.send_modify(|version| *version += 1);
    }

    /// 開始のコミット直後：通知の表・新しい日付の追跡・有効な期間の差し替えを 1 回の書きロックで行う（地域の門（書き）の下で呼ぶ）。
    /// 3 つを別々のロックで行うと、ほかの地域の開始が裏で起こした `refresh_windows`（このコミットの前に DB から読んだ期間の
    /// 一覧で作り直す）が通知の表を入れた後・期間を差し替える前に入り、`retain` でこの期間の通知の表を消す。表が無いと SSE は
    /// 10 回に 1 回（5 秒ごと）の SQL まで配らない（E867 #53725：最終日に asia が最初に開き、欧州の通知が約 3.5 秒遅れた）。
    /// 公開する差分の順（通知の表 → 日付 → 期間）は従来と同じ
    pub fn open_window(
        &self,
        window: PostingWindow,
        notifications: Vec<(String, String)>,
        fresh_date: Option<NaiveDate>,
    ) {
        crate::admission::mark_window_open(&window.region, window.local_date);
        crate::qtrace::window_opened(&window.id, &window.region);
        let mut inner = self.inner.write().unwrap();
        self.insert_window_notifications(&mut inner, &window.id, notifications);
        if let Some(date) = fresh_date {
            inner.tracked_dates.insert(date);
            self.publish(|| replication::Change::Date(date));
        }
        inner.windows.insert(window.region.clone(), window.clone());
        self.publish(|| replication::Change::Window(window));
        self.window_version.send_modify(|version| *version += 1);
    }

    fn insert_window_notifications(
        &self,
        inner: &mut Inner,
        window_id: &str,
        rows: Vec<(String, String)>,
    ) {
        inner
            .notifications
            .insert(window_id.to_owned(), rows.into_iter().collect());
        self.publish(|| replication::Change::Notifications {
            window_id: window_id.to_owned(),
            rows: inner.notifications[window_id]
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
        });
    }

    /// 開始のコミット時に、その日付の期間がほかに無いと同じトランザクションで確かめたとき、日付を追跡中（全員の件数0）にする。
    /// その日付の投稿は DB に1件も無いので、`load_day_counts` の空の結果と同じ（architect-cc の S01-cc）。門（書き）の下、
    /// `set_active_window` の前に呼ぶので、その期間への投稿の件数の反映（`record_created_post`）は必ず追跡中の日付に当たる。
    pub fn track_fresh_date(&self, date: NaiveDate) {
        let mut inner = self.inner.write().unwrap();
        inner.tracked_dates.insert(date);
        self.publish(|| replication::Change::Date(date));
    }

    /// 有効な投稿期間を DB から読み直し、待機中の SSE を起こす
    pub async fn refresh_windows(&self) {
        let _guard = self.windows_refresh.lock().await;
        // 期間の読み込みは件数のロックの外で行う（architect-cc の S01-cc）。件数の書きロックを持ったまま DB を読むと、
        // どの地域の開始の後でも全地域の投稿（件数の読みロック）が約1秒、最終日は約2秒止まった（H02-cc）。
        let windows = match load_windows(&self.db).await {
            Ok(windows) => windows,
            Err(err) => return self.disable("refresh_windows", &err),
        };
        let untracked = |windows: &FastMap<String, PostingWindow>| -> Vec<NaiveDate> {
            let inner = self.inner.read().unwrap();
            let mut dates: Vec<NaiveDate> = windows
                .values()
                .map(|window| window.local_date)
                .filter(|date| !inner.tracked_dates.contains(date))
                .collect();
            dates.sort_unstable();
            dates.dedup();
            dates
        };
        // 新しい日付は開始のコミット時に `track_fresh_date` で追跡中（件数0）になるので、ふつうは空。
        // 残るとき（初期化の直後など）だけ、従来どおり件数の書きロックの下で読み込む（取りこぼさない）。
        let (new_dates, counts, _counts_guard) = if untracked(&windows).is_empty() {
            (Vec::new(), Vec::new(), None)
        } else {
            let counts_guard = self.counts_refresh.write().await;
            let new_dates = untracked(&windows);
            let counts = match load_day_counts(&self.db, &new_dates, None).await {
                Ok(counts) => counts,
                Err(err) => return self.disable("refresh_windows", &err),
            };
            (new_dates, counts, Some(counts_guard))
        };
        {
            let mut inner = self.inner.write().unwrap();
            merge_loaded_windows(&mut inner, windows);
            for (author, date, active, deleted) in counts {
                inner.day_counts.insert((author, date), (active, deleted));
            }
            inner.tracked_dates.extend(new_dates);
            self.publish(|| replication::Change::windows(&inner));
        }
        self.window_version.send_modify(|version| *version += 1);
    }

    /// 投稿者の追跡中の日付の件数を DB から読み直す（投稿の作成・削除のコミット後）
    pub async fn refresh_day_counts(&self, author_id: &str) {
        let _all = self.counts_refresh.read().await;
        let _guard = self.key_refresh[key_shard("counts", author_id)]
            .lock()
            .await;
        let dates: Vec<NaiveDate> = self
            .inner
            .read()
            .unwrap()
            .tracked_dates
            .iter()
            .copied()
            .collect();
        let counts = match load_day_counts(&self.db, &dates, Some(author_id)).await {
            Ok(counts) => counts,
            Err(err) => return self.disable("refresh_day_counts", &err),
        };
        let mut inner = self.inner.write().unwrap();
        for date in &dates {
            inner.day_counts.remove(&(author_id.to_owned(), *date));
        }
        for (author, date, active, deleted) in counts {
            inner.day_counts.insert((author, date), (active, deleted));
        }
        inner.run_authors.insert(author_id.to_owned());
        self.publish(|| replication::Change::counts(&inner, author_id));
    }

    /// ログインの照合用（退会済みを含む。`SELECT ... FROM users WHERE username = $1` と同じ）
    pub fn user_by_username(&self, username: &str) -> Option<User> {
        let inner = self.inner.read().unwrap();
        let id = &inner.by_username.get(username)?.id;
        inner.users.get(id).map(|user| User::clone(user))
    }

    /// 利用者検索の候補。`users WHERE status='active' AND id<>viewer AND (cursor が空 OR (username,id)>cursor)
    /// ORDER BY username, id` を `matches` で絞り、どちら向きでもブロックしている相手を除いて先頭 `limit` 人を返す。
    /// DB の照合順序は C.UTF-8（コードポイント順）で、Rust の文字列の順と一致する。利用者名は一意。
    /// `query` は `normalize_search_text` 済み。利用者名・表示名の正規化は利用者の読み込み・読み直しの時に済ませておき
    /// （`UsernameEntry`）、走査では Mutex・ハッシュ・正規化をせずに部分一致だけを見る。一致した人だけ利用者を引く。
    pub fn search_users(
        &self,
        viewer: &str,
        cursor: Option<(&str, &str)>,
        query: &str,
        limit: usize,
    ) -> Vec<User> {
        let inner = self.inner.read().unwrap();
        let blocked = inner.blocks.get(viewer);
        let hits = inner.search_cache.hits(&inner.by_username, query);
        // カーソル（利用者名, ID）の後ろから。並びは利用者名の順（by_username の range と同じ）
        let start = cursor.map_or(0, |(name, _)| {
            hits.partition_point(|(username, _)| username.as_ref() < name)
        });
        let mut found = Vec::new();
        for (username, id) in &hits[start..] {
            if let Some((name, before_id)) = cursor
                && username.as_ref() == name
                && id.as_str() <= before_id
            {
                continue;
            }
            if id == viewer {
                continue;
            }
            let Some(user) = inner.users.get(id) else {
                continue;
            };
            if user.status != "active" || user.username.as_str() != username.as_ref() {
                continue;
            }
            if blocked.is_some_and(|ids| ids.contains(id)) {
                continue;
            }
            found.push(User::clone(user));
            if found.len() == limit {
                break;
            }
        }
        found
    }

    /// 2人の間の（ブロック, 友達）。ブロックはどちら向きでも true（`relationship::is_blocked` と同じ）、
    /// 友達は `post::get_friend_ids` に相手が含まれるかと同じ。どちらの辺も両側の集合に入れて保っている。
    pub fn relation(&self, a: &str, b: &str) -> (bool, bool) {
        let inner = self.inner.read().unwrap();
        let linked = |map: &FastMap<String, SharedSet>| {
            map.get(a).is_some_and(|others| others.contains(b))
        };
        (linked(&inner.blocks), linked(&inner.friends))
    }

    /// （有効な投稿数, 削除済みの投稿数）。追跡していない日付なら None（呼び出し側は DB に戻る）
    pub fn day_counts(&self, author_id: &str, date: NaiveDate) -> Option<(i64, i64)> {
        let inner = self.inner.read().unwrap();
        if !inner.tracked_dates.contains(&date) {
            return None;
        }
        Some(
            inner
                .day_counts
                .get(&(author_id.to_owned(), date))
                .copied()
                .unwrap_or((0, 0)),
        )
    }

    /// 閲覧者の地域の有効な期間の日付に、削除していない投稿があるか（`load_viewer_context` の has_posted_today）
    pub fn has_posted_today(&self, user: &User) -> Option<bool> {
        let Some(window) = self.active_window(&user.region) else {
            return Some(false);
        };
        self.day_counts(&user.id, window.local_date)
            .map(|(active, _)| active > 0)
    }

    /// 承認のcallbackが後続の解除より遅れることがあるため、現在の組を読み直す。
    /// 組ごとのロックの下で読むことで、古い成立の事実から閲覧権限を復活させない。
    pub async fn record_friendship(&self, a: &str, b: &str) {
        self.refresh_relationship(a, b).await;
    }

    /// 2人の間の友達・ブロック・両向きのフォローを DB から読み直す（友達の承認・解除、ブロック・解除、
    /// フォロー・解除のコミット後。ブロックは同じトランザクションで両向きのフォローを消す）
    /// 書き込みは2人の間の辺だけを変えるので、その組の辺だけを主キーの索引で読み直す。
    /// 同じ組の読み直しは組ごとのロックで順に行い（後から始まった読み直しが新しい状態を入れる）、
    /// 別の組は並行する（E35 で全体1つのロック＋2人の全辺の読み直しが友達申請を平均3秒待たせた）。
    pub async fn refresh_relationship(&self, a: &str, b: &str) {
        let _ = self.refresh_relationship_ack(a, b).await;
    }

    async fn refresh_relationship_ack(
        &self, a: &str, b: &str,
    ) -> Option<crate::replica::relationship_ack::RelationshipAck> {
        let (low, high) = if a <= b { (a, b) } else { (b, a) };
        let _graph = self.graph_refresh.read().await;
        let _pair = self.pair_refresh[pair_shard(low, high)].lock().await;
        let row: Result<(bool, bool, bool, bool), sqlx::Error> = sqlx::query_as(
            "SELECT EXISTS(SELECT 1 FROM friendships WHERE (user_low_id = $1 AND user_high_id = $2) OR (user_low_id = $2 AND user_high_id = $1)), \
             EXISTS(SELECT 1 FROM block_relations WHERE (blocker_id = $1 AND blocked_id = $2) OR (blocker_id = $2 AND blocked_id = $1)), \
             EXISTS(SELECT 1 FROM follows WHERE follower_id = $1 AND followee_id = $2), \
             EXISTS(SELECT 1 FROM follows WHERE follower_id = $2 AND followee_id = $1)",
        )
        .bind(low)
        .bind(high)
        .fetch_one(&self.db)
        .await;
        let (friend, blocked, low_follows, high_follows) = match row {
            Ok(row) => row,
            Err(err) => {
                self.disable("refresh_relationship", &err.into());
                return None;
            }
        };
        let mut inner = self.inner.write().unwrap();
        // Always include the graph audience, even if a concurrent callback has
        // already installed this friendship. Comparing only the last delta could
        // let the original approval return without its third-party readers.
        let ack = crate::regional_session::owner_configured()
            .then(|| relationship_ack::scope(&inner, low, high));
        let removed_friend = !friend
            && inner.friends.get(low).is_some_and(|friends| friends.contains(high));
        set_edge(&mut inner.friends, low, high, friend);
        set_edge(&mut inner.blocks, low, high, blocked);
        set_follow(&mut inner.follows, low, high, low_follows);
        set_follow(&mut inner.follows, high, low, high_follows);
        if let Some(journal) = &self.replication {
            journal.publish_with_audience_barrier(
                replication::Change::relationship(&inner, low, high), removed_friend,
            );
        }
        ack
    }

    /// 投稿1件を DB から読み直す（作成・更新・削除のコミット後）
    pub async fn refresh_post(&self, post_id: &str) {
        // メモリに無かった投稿が入ったら、反応した利用者も読み直す（ccarch-N14 の自己修復）。
        // 期間の刈り込みで投稿と反応した利用者が外れた後に、投稿だけが戻ると推薦の「友達の反応」が欠ける。
        if self.refresh_post_only(post_id).await {
            self.refresh_engagement_only(post_id).await;
        }
    }

    /// コミット済みの新しい投稿を、書いた値からメモリへ入れる（ccarch-N17）。
    /// - 投稿：その期間がまだ有効なときだけ入れる（`load_active_posts` と同じ条件。期間の切り替えと同じ `inner` のロックの下で判定）。
    ///   すでに入っていれば（反応の読み直しが先に自己修復した）そのまま。新しい投稿にはまだ反応が無い（ID は応答で初めて渡る）。
    /// - 件数：投稿のトランザクションで「その日の有効な投稿0件」を確かめてから入れたので、コミット後は有効1件。
    ///   その日付をまだ追っていなければ何もしない（期間の読み直しが DB から読み込む）。期間が終わっていたら DB から読み直す。
    /// - 削除の読み直しが先に走って「行なし」を記録していれば（`gone_posts`）、入れずに件数を DB から読み直す。
    pub async fn record_created_post(&self, post: &Post) {
        let date = {
            crate::replica::request_stage("post_refresh_read");
            let _all = self.posts_refresh.read().await;
            crate::replica::request_stage("post_refresh_key");
            let _guard = self.key_refresh[key_shard("post", &post.id)].lock().await;
            let mut inner = self.inner.write().unwrap();
            // 先に削除などの読み直しが「行なし」を確かめた投稿は入れず、件数も DB から読み直す
            let date = inner
                .windows
                .values()
                .find(|window| window.id == post.posting_window_id)
                .map(|window| window.local_date)
                .filter(|_| !inner.gone_posts.contains(&post.id));
            if date.is_some() && !inner.posts.contains_key(&post.id) {
                insert_post(&mut inner, post.clone());
                self.publish(|| replication::Change::post(&inner, &post.id));
            }
            date
        };
        // 期間の日付が分からない（期間の終了・先に削除の読み直し）なら Memories の写しは作者ごと捨てる
        self.memories_post_created(post, date);
        if date.is_some() {
            self.image_index_add_post(post);
        }
        let Some(date) = date else {
            return self.refresh_day_counts(&post.author_id).await;
        };
        let needs_refresh = {
            crate::replica::request_stage("post_counts_read");
            let _all = self.counts_refresh.read().await;
            crate::replica::request_stage("post_counts_key");
            let _guard = self.key_refresh[key_shard("counts", &post.author_id)]
                .lock()
                .await;
            let mut inner = self.inner.write().unwrap();
            // ロック待ちの間に削除・期間終了の読み直しが走り得る。
            // goneだけではDB上の削除とは限らないので、その場合の件数は読み直す。
            let gone = inner.gone_posts.contains(&post.id);
            if inner.tracked_dates.contains(&date) && !gone {
                inner
                    .day_counts
                    .entry((post.author_id.clone(), date))
                    .or_insert((0, 0))
                    .0 = 1;
                inner.run_authors.insert(post.author_id.clone());
                self.publish(|| replication::Change::counts(&inner, &post.author_id));
            }
            gone
        };
        if needs_refresh {
            // refreshも同じcounts/keyロックを取るため、すべて放した後に呼ぶ。
            crate::replica::request_stage("post_counts_refresh");
            self.refresh_day_counts(&post.author_id).await;
        }
    }

    /// 投稿1件を読み直す。メモリに無かった投稿が入ったら true
    async fn refresh_post_only(&self, post_id: &str) -> bool {
        let _all = self.posts_refresh.read().await;
        let _guard = self.key_refresh[key_shard("post", post_id)].lock().await;
        let posts = match load_active_posts(&self.db, Some(post_id)).await {
            Ok(posts) => posts,
            Err(err) => {
                self.disable("refresh_post", &err);
                return false;
            }
        };
        let mut inner = self.inner.write().unwrap();
        let was_absent = !inner.posts.contains_key(post_id);
        remove_post(&mut inner, post_id);
        let present = !posts.is_empty();
        if !present {
            inner.gone_posts.insert(post_id.to_owned());
        }
        for post in posts {
            insert_post(&mut inner, post);
        }
        self.publish(|| replication::Change::post(&inner, post_id));
        was_absent && present
    }

    /// `load_viewer_context` と同じ文脈をメモリで作る。アクティブでない利用者は None
    /// フォローしている相手（`SELECT followee_id FROM follows WHERE follower_id = $1` と同じ）
    pub fn followees(&self, user_id: &str) -> HashSet<String> {
        let inner = self.inner.read().unwrap();
        inner.follows.get(user_id).cloned().unwrap_or_default()
    }

    pub fn viewer_context(
        &self,
        viewer_id: &str,
        with_friends_of_friends: bool,
    ) -> Option<ViewerContext> {
        let user = self.user_arc(viewer_id)?;
        let has_posted_today = self.has_posted_today(&user)?;
        let inner = self.inner.read().unwrap();
        let friends = inner.friends.get(viewer_id).cloned().unwrap_or_default();
        let blocked = inner.blocks.get(viewer_id).cloned().unwrap_or_default();
        // E577（E574 の asia1 の perf：SipHash が bulk 0.73%＋tokio 0.31%）：fof の集合と推薦の局所の表を foldhash にする
        let (friends_of_friends, mutual_friends) = if with_friends_of_friends {
            viewer_neighbors::collect(&inner.friends, &friends, viewer_id)
        } else {
            (FastSet::default(), FastMap::default())
        };
        Some(ViewerContext {
            user,
            has_posted_today,
            friends,
            friends_of_friends,
            mutual_friends,
            blocked,
        })
    }

    /// 有効な期間の投稿（投稿者がアクティブなものだけ）。無ければ None（呼び出し側は DB に戻る）
    pub fn active_post_with_author(&self, post_id: &str) -> Option<PostWithAuthor> {
        let inner = self.inner.read().unwrap();
        let post = inner.posts.get(post_id)?;
        if !inner
            .windows
            .values()
            .any(|w| w.id == post.posting_window_id)
        {
            return None;
        }
        let author = inner.users.get(&post.author_id)?;
        if author.status != "active" {
            return None;
        }
        Some(PostWithAuthor {
            post: post.clone(),
            author: User::clone(author),
        })
    }

    /// `post_permissions` と同じ判定をメモリで行う。投稿が有効な期間に無い・閲覧者の文脈が作れないときは None
    pub(crate) fn post_permissions(
        &self,
        viewer_id: &str,
        post_id: &str,
    ) -> Option<PostPermissions> {
        let post = self.active_post_with_author(post_id)?.post;
        self.permissions_for(viewer_id, &post)
    }

    /// `active_post_with_author` で得た（有効な期間の）投稿について、`post_permissions` と同じ判定をする。
    /// can_view は `ViewerContext::can_view` と同じ（有効な期間の投稿は window_ended_at が無い）。
    /// 閲覧者がアクティブでない・今日の投稿の有無が決まらないときは None（呼び出し側は DB に戻る）
    pub(crate) fn permissions_for(&self, viewer_id: &str, post: &Post) -> Option<PostPermissions> {
        // `viewer_context` と同じ条件（アクティブな閲覧者・今日の投稿の有無が決まること）で None を返す。
        // 閲覧者の友達・友達の友達の集合は複製せず、投稿者1人について引く（refactor-R7：コメント・RealMoji ごとに
        // 友達数×その友達数の文字列を複製していた）
        let viewer = self.user(viewer_id)?;
        let has_posted_today = self.has_posted_today(&viewer)?;
        let inner = self.inner.read().unwrap();
        let author = post.author_id.as_str();
        let viewer_friends = inner.friends.get(viewer_id);
        let own_post = post.author_id == viewer.id;
        let window_active = true;
        let blocked = inner
            .blocks
            .get(viewer_id)
            .is_some_and(|ids| ids.contains(author));
        let friend = !own_post
            && matches!(post.visibility.as_str(), "friends" | "friends_of_friends")
            && viewer_friends.is_some_and(|ids| ids.contains(author));
        let friend_of_friend = !own_post
            && post.visibility == "friends_of_friends"
            && viewer_friends.into_iter().flat_map(|ids| ids.iter()).any(|friend| {
                inner
                    .friends
                    .get(friend)
                    .is_some_and(|ids| ids.contains(author))
            });
        let can_view = own_post
            || (window_active
                && has_posted_today
                && !blocked
                && match post.visibility.as_str() {
                    "public" => true,
                    "friends" => friend,
                    "friends_of_friends" => friend || friend_of_friend,
                    _ => false,
                });
        let can_comment = can_view
            && window_active
            && if own_post {
                has_posted_today
            } else {
                post.visibility == "public" || friend
            };
        Some(PostPermissions {
            can_view,
            can_comment,
        })
    }

    /// 投稿1件の反応した利用者を DB から読み直す（コメント・RealMoji の作成・削除のコミット後）
    pub async fn refresh_engagement(&self, post_id: &str) {
        // 可否キャッシュは refresh_engagement_only が前後の RealMoji の差で外す
        self.image_index_revoke_realmojis(post_id);
        self.refresh_engagement_only(post_id).await;
        // 投稿がメモリから外れていたら（期間の刈り込みの競合など）投稿も入れ直す（ccarch-N14 の自己修復）
        let author = self
            .inner
            .read()
            .unwrap()
            .posts
            .get(post_id)
            .map(|post| post.author_id.clone());
        if author.is_none() {
            self.refresh_post_only(post_id).await;
        }
        // 過去の投稿（メモリの Inner に無い）の削除・作成も含め、Memories の写しを投稿1件分読み直す
        self.memories_refresh_engagement(post_id, author.as_deref())
            .await;
    }

    /// コミット済みの新しいコメントを、書いた行からメモリへ入れる（ccarch-N18）。読み直し（コメント一覧・RealMoji 一覧の2文、投稿ごとのロックの下）の代わり。
    /// 投稿がメモリに無ければ従来の読み直し（N14 の自己修復を含む）。同じ投稿の読み直しとは投稿ごとの分割ロックで順に行う。
    pub async fn record_comment(&self, comment: &crate::comment_model::Comment) {
        let applied = {
            let _graph = self.graph_refresh.read().await;
            let _guard = self.engagement_refresh[pair_shard(&comment.post_id, "")]
                .lock()
                .await;
            let mut inner = self.inner.write().unwrap();
            if let Some(author) = inner.posts.get(&comment.post_id).map(|p| p.author_id.clone()) {
                let list = inner.comments.entry(comment.post_id.clone()).or_default();
                if !list.iter().any(|c| c.id == comment.id) {
                    list.push(comment.clone());
                }
                inner
                    .engagers
                    .entry(comment.post_id.clone())
                    .or_default()
                    .insert(comment.author_id.clone());
                self.publish(|| replication::Change::engagement(&inner, &comment.post_id));
                drop(inner);
                // 同じ投稿の分割ロックの下で Memories の写しにも入れる
                self.memories_comment_added(Some(&author), comment);
                true
            } else {
                false
            }
        };
        if !applied {
            self.refresh_engagement(&comment.post_id).await;
        }
    }

    /// コミット済みの新しい RealMoji を、書いた行からメモリへ入れる（ccarch-N18）。同じ利用者の前の RealMoji は
    /// 置き換え（`replaced_at` を入れたのと同じ）。より新しいものが先に入っていれば、この行は置き換え済みなので入れない。
    pub async fn record_realmoji(&self, reaction: &crate::realmoji::RealMoji) {
        // 差し替えで前の RealMoji の画像が見えなくなるので、その画像だけ可否キャッシュから外す
        // （投稿がメモリに無いときは refresh_engagement が前後の差で外す）
        let applied = {
            let _graph = self.graph_refresh.read().await;
            let _guard = self.engagement_refresh[pair_shard(&reaction.post_id, "")]
                .lock()
                .await;
            let mut inner = self.inner.write().unwrap();
            if let Some(author) = inner.posts.get(&reaction.post_id).map(|p| p.author_id.clone()) {
                let list = inner.realmojis.entry(reaction.post_id.clone()).or_default();
                let newer = list.iter().any(|r| {
                    r.reactor_id == reaction.reactor_id
                        && (r.created_at, r.id.as_str())
                            >= (reaction.created_at, reaction.id.as_str())
                });
                let hidden: Vec<String> = if newer {
                    vec![reaction.image_id.clone()]
                } else {
                    let hidden = list
                        .iter()
                        .filter(|r| r.reactor_id == reaction.reactor_id)
                        .map(|r| r.image_id.clone())
                        .collect();
                    list.retain(|r| r.reactor_id != reaction.reactor_id);
                    list.push(reaction.clone());
                    hidden
                };
                if !hidden.is_empty() {
                    self.forget_image_authorizations(hidden);
                }
                inner
                    .engagers
                    .entry(reaction.post_id.clone())
                    .or_default()
                    .insert(reaction.reactor_id.clone());
                inner.run_engaged.insert(reaction.post_id.clone());
                self.publish(|| replication::Change::engagement(&inner, &reaction.post_id));
                drop(inner);
                // 同じ投稿の分割ロックの下で Memories の写しにも同じ置き換えを当てる
                self.memories_realmoji_added(Some(&author), reaction);
                // 画像の索引も同じ判定で：入れたなら同じ人の前の画像を外して新しい画像を入れる。
                // より新しいものが先に入っていた（遅れた通知）なら、その投稿の RealMoji を索引から外して SQL に任せる
                if newer {
                    self.image_index_revoke_realmojis(&reaction.post_id);
                } else {
                    self.image_index_replace_realmoji(&author, reaction);
                }
                true
            } else {
                false
            }
        };
        if !applied {
            self.refresh_engagement(&reaction.post_id).await;
        }
    }

    async fn refresh_engagement_only(&self, post_id: &str) {
        // 同じ投稿の読み直しは投稿ごとの分割ロックで順に、別の投稿は並行する。全体の読み直しとは graph_refresh で排他
        let _graph = self.graph_refresh.read().await;
        let _guard = self.engagement_refresh[pair_shard(post_id, "")]
            .lock()
            .await;
        let (comments, realmojis) = match load_interactions(&self.db, Some(post_id)).await {
            Ok(lists) => lists,
            Err(err) => return self.disable("refresh_engagement", &err),
        };
        let mut inner = self.inner.write().unwrap();
        // 読み直しで消えた RealMoji（差し替え・削除）の画像だけ外す。投稿がメモリに無い（過去の期間）か
        // 前の一覧が無ければ、メモリの一覧は DB と一致している保証が無いので全消去（hdymac verify-auth-cache の FAIL）
        let tracked = inner.posts.contains_key(post_id);
        match inner.realmojis.get(post_id).filter(|_| tracked) {
            Some(previous) => {
                let current: HashSet<&str> =
                    realmojis.iter().map(|r| r.image_id.as_str()).collect();
                let hidden: Vec<String> = previous
                    .iter()
                    .filter(|r| !current.contains(r.image_id.as_str()))
                    .map(|r| r.image_id.clone())
                    .collect();
                if !hidden.is_empty() {
                    self.forget_image_authorizations(hidden);
                }
            }
            None => self.invalidate_image_authorizations(),
        }
        inner.engagers.remove(post_id);
        add_engagers(&mut inner.engagers, &comments, &realmojis);
        inner.comments.insert(post_id.to_owned(), comments);
        inner.realmojis.insert(post_id.to_owned(), realmojis);
        inner.run_engaged.insert(post_id.to_owned());
        self.publish(|| replication::Change::engagement(&inner, post_id));
    }

    /// コメント・RealMoji の ID から投稿を引いて読み直す（削除のコミット後）
    pub async fn refresh_engagement_of(&self, table: &str, id: &str) {
        let query = match table {
            "comments" => "SELECT post_id FROM comments WHERE id = $1",
            _ => "SELECT post_id FROM realmojis WHERE id = $1",
        };
        let post_id: Result<Option<String>, sqlx::Error> = sqlx::query_scalar(query)
            .bind(id)
            .fetch_optional(&self.db)
            .await;
        match post_id {
            Ok(Some(post_id)) => self.refresh_engagement(&post_id).await,
            Ok(None) => {}
            Err(err) => self.disable("refresh_engagement_of", &err.into()),
        }
    }

    /// `recommendation_scores` と同じ式（10×友達の反応＋3×共通の友達＋min(つながり,30)）
    pub fn recommendation_scores(
        &self,
        viewer: &ViewerContext,
        posts: &[&PostWithAuthor],
    ) -> HashMap<String, i64> {
        let inner = self.inner.read().unwrap();
        let mut connections: FastMap<&str, i64> = FastMap::default();
        let mut scores = HashMap::with_capacity(posts.len());
        for post in posts {
            scores.insert(
                post.post.id.clone(),
                feed_rank::score(&inner, viewer, &post.post, &mut connections),
            );
        }
        scores
    }

    /// `GET /api/posts/me/current` の答え（ccarch-N6 段階(2e)）。
    /// Some(None)：今日（利用者の地域の有効な期間の日付）の投稿が無い。Some(Some)：有効な期間にある今日の投稿。
    /// None：メモリでは決められない（追跡していない日付、今日の投稿が終わった期間にある等）→ 呼び出し側は DB に戻る。
    pub fn my_current_post(&self, user_id: &str) -> Option<Option<Post>> {
        let user = self.user(user_id)?;
        let window = self.active_window(&user.region)?;
        let (active, _) = self.day_counts(user_id, window.local_date)?;
        if active == 0 {
            return Some(None);
        }
        let inner = self.inner.read().unwrap();
        let dates: HashMap<&str, NaiveDate> = inner
            .windows
            .values()
            .map(|w| (w.id.as_str(), w.local_date))
            .collect();
        let found = inner
            .posts_by_author
            .get(user_id)
            .into_iter()
            .flatten()
            .filter_map(|id| inner.posts.get(id))
            .find(|post| dates.get(post.posting_window_id.as_str()) == Some(&window.local_date))
            .cloned();
        found.map(Some)
    }

    /// 画像が「有効な期間の削除されていない投稿の画像で、投稿者がアクティブ」なら、その投稿者の secret_key_hash（署名鍵の元）を返す。
    /// 画像 API の可否（投稿の画像の条件）が真になる場合だけを答え、それ以外（過去の投稿・プロフィール・RealMoji の画像、削除済み）は None で SQL に任せる。
    /// 画像がアクティブな利用者の現在のプロフィール画像なら、その利用者の secret_key_hash を返す
    /// （画像 API の SQL の「u.profile_image_id = i.id」の条件。プロフィール画像は本人が所有者として作る）。
    /// それ以外は None で、投稿の画像の判定か SQL に任せる。
    pub fn visible_profile_image(&self, image_id: &str) -> Option<String> {
        let inner = self.inner.read().unwrap();
        let user = inner.users.get(inner.profile_by_image.get(image_id)?)?;
        (user.status == "active" && user.profile_image_id.as_deref() == Some(image_id))
            .then(|| user.secret_key_hash.clone())
    }

    pub fn visible_post_image(&self, image_id: &str) -> Option<String> {
        let inner = self.inner.read().unwrap();
        let post = inner.posts.get(inner.post_by_image.get(image_id)?)?;
        if post.image_id != image_id {
            return None;
        }
        let author = inner.users.get(&post.author_id)?;
        (author.status == "active").then(|| author.secret_key_hash.clone())
    }

    /// テスト用：期間の刈り込みの競合で投稿と反応した利用者がメモリから外れた状態を作る
    #[cfg(test)]
    pub(crate) fn forget_post_for_test(&self, post_id: &str) {
        let mut inner = self.inner.write().unwrap();
        remove_post(&mut inner, post_id);
        inner.engagers.remove(post_id);
    }

    #[cfg(test)]
    pub(crate) fn has_post_for_test(&self, post_id: &str) -> bool {
        self.inner.read().unwrap().posts.contains_key(post_id)
    }

    #[cfg(test)]
    pub(crate) fn post_for_test(&self, post_id: &str) -> Option<Post> {
        self.inner.read().unwrap().posts.get(post_id).cloned()
    }

    /// 開始のトランザクションで作った通知（利用者, 通知 ID）を入れる（コミット後・期間の更新の前に呼ぶ。段階2g）
    pub fn set_window_notifications(&self, window_id: &str, rows: Vec<(String, String)>) {
        let mut inner = self.inner.write().unwrap();
        self.insert_window_notifications(&mut inner, window_id, rows);
    }

    /// SSE の通知をメモリで決める（段階2g）。利用者の地域の有効な期間が接続より後に始まり、その期間の通知があれば返す。
    /// Some(None)：配信するものが無い。None：メモリでは決められない（期間の通知を持っていない）→ SQL に戻る。
    pub fn notification_for(
        &self,
        user_id: &str,
        region: &str,
        connected_at: DateTime<Utc>,
    ) -> Option<Option<crate::notification::GetNotificationsResponse>> {
        let window = self.active_window(region)?;
        if window.starts_at <= connected_at {
            return Some(None);
        }
        let inner = self.inner.read().unwrap();
        let by_user = inner.notifications.get(&window.id)?;
        Some(
            by_user
                .get(user_id)
                .map(|id| crate::notification::GetNotificationsResponse {
                    id: id.clone(),
                    posting_window_id: window.id.clone(),
                    region: window.region.clone(),
                    created_at: window.starts_at,
                }),
        )
    }

    /// コメント一覧（`select_comments_with_author` の「c.post_id = 投稿 AND (created_at, id) > カーソル ORDER BY created_at, id LIMIT 51」と同じ）。
    /// 投稿が有効な期間に無ければ None（SQL に戻る）。段階2h
    pub fn post_comments(
        &self,
        post_id: &str,
        after_created_at: Option<DateTime<Utc>>,
        after_id: &str,
    ) -> Option<Vec<crate::comment_model::CommentWithAuthor>> {
        self.post_comments_with(post_id, after_created_at, after_id, |comment, author| {
            crate::comment_model::CommentWithAuthor {
                comment: comment.clone(),
                author: author.clone(),
            }
        })
    }

    /// perf-2（implementer-02）：`post_comments` と同じ行を、読み取りロックの中で `build(コメント, 書いた利用者)` に渡して
    /// 応答の項目だけを作る（1 行ごとに Comment と User（文字列 9 つと image_key）を複製しない）。並び・件数・条件は同じ
    pub fn post_comments_with<T>(
        &self,
        post_id: &str,
        after_created_at: Option<DateTime<Utc>>,
        after_id: &str,
        mut build: impl FnMut(&crate::comment_model::Comment, &User) -> T,
    ) -> Option<Vec<T>> {
        let inner = self.inner.read().unwrap();
        inner.posts.get(post_id)?;
        let mut rows: Vec<&crate::comment_model::Comment> = inner
            .comments
            .get(post_id)
            .into_iter()
            .flatten()
            .filter(|c| {
                inner
                    .users
                    .get(&c.author_id)
                    .is_some_and(|u| u.status == "active")
            })
            .filter(|c| {
                after_created_at.is_none_or(|at| (c.created_at, c.id.as_str()) > (at, after_id))
            })
            .collect();
        rows.sort_by(|a, b| (a.created_at, a.id.as_str()).cmp(&(b.created_at, b.id.as_str())));
        rows.truncate(51);
        Some(
            rows.into_iter()
                .map(|c| build(c, &inner.users[&c.author_id]))
                .collect(),
        )
    }

    /// RealMoji 一覧（`select_current_real_mojis` の「r.post_id = 投稿 AND (created_at, id) < カーソル ORDER BY created_at DESC, id DESC LIMIT 51」と同じ）。段階2h
    pub fn post_realmojis(
        &self,
        post_id: &str,
        before_created_at: Option<DateTime<Utc>>,
        before_id: &str,
    ) -> Option<Vec<crate::realmoji::RealMojiWithReactor>> {
        self.post_realmojis_with(
            post_id,
            before_created_at,
            before_id,
            |real_moji, reactor| crate::realmoji::RealMojiWithReactor {
                real_moji: real_moji.clone(),
                reactor: reactor.clone(),
            },
        )
    }

    /// perf-2：`post_realmojis` と同じ行を、読み取りロックの中で `build(RealMoji, 反応した利用者)` に渡す（複製しない）
    pub fn post_realmojis_with<T>(
        &self,
        post_id: &str,
        before_created_at: Option<DateTime<Utc>>,
        before_id: &str,
        mut build: impl FnMut(&crate::realmoji::RealMoji, &User) -> T,
    ) -> Option<Vec<T>> {
        let inner = self.inner.read().unwrap();
        inner.posts.get(post_id)?;
        let mut rows: Vec<&crate::realmoji::RealMoji> = inner
            .realmojis
            .get(post_id)
            .into_iter()
            .flatten()
            .filter(|r| {
                inner
                    .users
                    .get(&r.reactor_id)
                    .is_some_and(|u| u.status == "active")
            })
            .filter(|r| {
                before_created_at.is_none_or(|at| (r.created_at, r.id.as_str()) < (at, before_id))
            })
            .collect();
        rows.sort_by(|a, b| (b.created_at, b.id.as_str()).cmp(&(a.created_at, a.id.as_str())));
        rows.truncate(51);
        Some(
            rows.into_iter()
                .map(|r| build(r, &inner.users[&r.reactor_id]))
                .collect(),
        )
    }

    #[cfg(test)]
    pub(crate) fn engagers_of(&self, post_id: &str) -> HashSet<String> {
        self.inner
            .read()
            .unwrap()
            .engagers
            .get(post_id)
            .cloned()
            .unwrap_or_default()
    }

    /// フィードの候補。時系列は51件、推薦は対象作者の全件を返し、採点前に打ち切らない。
    pub fn feed_posts(
        &self,
        viewer: &ViewerContext,
        feed: &str,
        before_posted_at: Option<DateTime<Utc>>,
        before_id: &str,
    ) -> Option<Vec<PostWithAuthor>> {
        self.feed_posts_with_index(
            viewer,
            feed,
            before_posted_at,
            before_id,
            public_feed::enabled(),
        )
    }

    fn feed_posts_with_index(
        &self,
        viewer: &ViewerContext,
        feed: &str,
        before_posted_at: Option<DateTime<Utc>>,
        before_id: &str,
        indexed_public: bool,
    ) -> Option<Vec<PostWithAuthor>> {
        if !matches!(
            feed,
            "friends" | "public" | "friends-of-friends" | "following"
        ) {
            return None;
        }
        let inner = self.inner.read().unwrap();
        if feed == "friends-of-friends" {
            // get_feed_handler の matches_feed と同じ作者に先に絞る。
            // 無関係な公開投稿や友達の投稿は応答で捨てるため、走査・複製しない。
            // 推薦は古い投稿が高得点になるので、時刻カーソルや51件の上限はまだ掛けない。
            let mut candidates = feed_rank::candidates(&inner, viewer);
            candidates
                .sort_by(|a, b| (b.posted_at, b.id.as_str()).cmp(&(a.posted_at, a.id.as_str())));
            return Some(
                candidates
                    .into_iter()
                    .map(|post| PostWithAuthor {
                        post: post.clone(),
                        author: User::clone(&inner.users[&post.author_id]),
                    })
                    .collect(),
            );
        }
        if !viewer.has_posted_today {
            return Some(Vec::new());
        }
        let active: FastSet<&str> = inner.windows.values().map(|w| w.id.as_str()).collect();
        let accept = |post: &Post| -> bool {
            active.contains(post.posting_window_id.as_str())
                && post.author_id != viewer.user.id
                && !viewer.blocked.contains(&post.author_id)
                && before_posted_at
                    .is_none_or(|at| (post.posted_at, post.id.as_str()) < (at, before_id))
                && match feed {
                    "friends" => {
                        viewer.friends.contains(&post.author_id)
                            && matches!(
                                post.visibility.as_str(),
                                "public" | "friends" | "friends_of_friends"
                            )
                    }
                    // select_feed_posts の following と同じ：フォローしている相手の投稿のうち、公開・友達限定（友達）・
                    // 友達の友達まで（友達か友達の友達）。呼び出し側は viewer の友達の友達を作ってから渡す
                    "following" => match post.visibility.as_str() {
                        "public" => true,
                        "friends" => viewer.friends.contains(&post.author_id),
                        "friends_of_friends" => {
                            viewer.friends.contains(&post.author_id)
                                || viewer.friends_of_friends.contains(&post.author_id)
                        }
                        _ => false,
                    },
                    _ => post.visibility == "public",
                }
        };
        let indexed = feed == "public" && indexed_public;
        let mut candidates: Vec<&Post> = if indexed {
            inner
                .public_posts
                .newest_before(&inner.posts, before_posted_at, before_id)
                .filter(|post| {
                    accept(post)
                        && inner
                            .users
                            .get(&post.author_id)
                            .is_some_and(|author| author.status == "active")
                })
                .take(51)
                .collect()
        } else if feed == "friends" {
            viewer
                .friends
                .iter()
                .filter_map(|friend| inner.posts_by_author.get(friend))
                .flatten()
                .filter_map(|id| inner.posts.get(id))
                .filter(|post| accept(post))
                .collect()
        } else if feed == "following" {
            inner
                .follows
                .get(&viewer.user.id)
                .into_iter()
                .flatten()
                .filter_map(|followee| inner.posts_by_author.get(followee))
                .flatten()
                .filter_map(|id| inner.posts.get(id))
                .filter(|post| accept(post))
                .collect()
        } else {
            inner.posts.values().filter(|post| accept(post)).collect()
        };
        if !indexed {
            candidates.retain(|post| {
                inner
                    .users
                    .get(&post.author_id)
                    .is_some_and(|author| author.status == "active")
            });
            let newest_first = |a: &&Post, b: &&Post| {
                (b.posted_at, b.id.as_str()).cmp(&(a.posted_at, a.id.as_str()))
            };
            if candidates.len() > 51 {
                // 認可後の上位51件だけを並べる。IDが一意なので、同時刻も順序は決まる。
                candidates.select_nth_unstable_by(51, newest_first);
                candidates.truncate(51);
            }
            candidates.sort_by(newest_first);
        }
        Some(
            candidates
                .into_iter()
                .map(|post| PostWithAuthor {
                    post: post.clone(),
                    author: User::clone(&inner.users[&post.author_id]),
                })
                .collect(),
        )
    }
}


mod image_index;
mod memories;
mod public_feed;
mod viewer_neighbors;

#[cfg(test)]
mod feed_selection_tests;

#[cfg(test)]
mod recommendation_tests;

#[cfg(test)]
mod tests;

#[cfg(test)]
mod scenario;

#[cfg(test)]
mod image_authorization_cache_tests;
