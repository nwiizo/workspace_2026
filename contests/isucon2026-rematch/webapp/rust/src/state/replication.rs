//! Wire changes describe the already committed values in Inner. Publishing runs
//! under the same Inner write lock as the mutation, so sequence order is apply order.
use super::*;
use crate::comment_model::Comment;
use crate::realmoji::RealMoji;
use crate::replica::{Batch, Cursor, Journal};

#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct Snapshot(Inner);

impl Snapshot {
    pub(crate) fn session_generation(&self) -> Option<String> {
        self.0.session_generation.clone()
    }
}

#[derive(Clone, Serialize, Deserialize)]
pub(crate) enum Change {
    SessionAuthority {
        user_id: String,
        region: String,
    },
    User {
        id: String,
        user: Option<User>,
    },
    Sessions {
        user_id: String,
        rows: Vec<(String, CachedSession)>,
    },
    Window(PostingWindow),
    Date(NaiveDate),
    Windows {
        windows: FastMap<String, PostingWindow>,
        dates: FastSet<NaiveDate>,
        counts: Vec<((String, NaiveDate), (i64, i64))>,
    },
    Counts {
        author: String,
        rows: Vec<(NaiveDate, (i64, i64))>,
    },
    Relationship {
        a: String,
        b: String,
        friend: bool,
        blocked: bool,
        // main のフォローのメモリ化（following feed・関係の判定）。a→b と b→a
        #[serde(default)]
        a_follows: bool,
        #[serde(default)]
        b_follows: bool,
    },
    Post {
        id: String,
        post: Option<Post>,
        gone: bool,
    },
    Engagement {
        post_id: String,
        comments: Vec<Comment>,
        realmojis: Vec<RealMoji>,
        engagers: HashSet<String>,
    },
    Notifications {
        window_id: String,
        rows: HashMap<String, String>,
    },
}

impl Change {
    pub(super) fn user(inner: &Inner, id: &str) -> Self {
        Self::User {
            id: id.to_owned(),
            user: inner.users.get(id).map(|user| User::clone(user)),
        }
    }

    pub(super) fn sessions(inner: &Inner, id: &str) -> Self {
        Self::Sessions {
            user_id: id.to_owned(),
            rows: inner
                .sessions_by_user
                .get(id)
                .into_iter()
                .flatten()
                .filter_map(|token| {
                    inner
                        .sessions
                        .get(token)
                        .map(|s| (token.clone(), s.clone()))
                })
                .collect(),
        }
    }

    /// 延長戦 15：履歴の複製（Memories・export の認可と、走行中に変わった作者の判定）に要る差分か
    pub(crate) fn for_history(&self) -> bool {
        matches!(
            self,
            Self::User { .. }
                | Self::SessionAuthority { .. }
                | Self::Sessions { .. }
                | Self::Counts { .. }
                | Self::Post { .. }
                | Self::Date(_)
        )
    }

    pub(super) fn windows(inner: &Inner) -> Self {
        Self::Windows {
            windows: inner.windows.clone(),
            dates: inner.tracked_dates.clone(),
            counts: inner
                .day_counts
                .iter()
                .map(|(k, v)| (k.clone(), *v))
                .collect(),
        }
    }

    pub(super) fn counts(inner: &Inner, author: &str) -> Self {
        Self::Counts {
            author: author.to_owned(),
            rows: inner
                .tracked_dates
                .iter()
                .filter_map(|date| {
                    inner
                        .day_counts
                        .get(&(author.to_owned(), *date))
                        .map(|count| (*date, *count))
                })
                .collect(),
        }
    }

    pub(super) fn relationship(inner: &Inner, a: &str, b: &str) -> Self {
        Self::Relationship {
            a: a.to_owned(),
            b: b.to_owned(),
            friend: inner.friends.get(a).is_some_and(|ids| ids.contains(b)),
            blocked: inner.blocks.get(a).is_some_and(|ids| ids.contains(b)),
            a_follows: inner.follows.get(a).is_some_and(|ids| ids.contains(b)),
            b_follows: inner.follows.get(b).is_some_and(|ids| ids.contains(a)),
        }
    }

    pub(super) fn post(inner: &Inner, id: &str) -> Self {
        Self::Post {
            id: id.to_owned(),
            post: inner.posts.get(id).cloned(),
            gone: inner.gone_posts.contains(id),
        }
    }

    pub(super) fn engagement(inner: &Inner, id: &str) -> Self {
        Self::Engagement {
            post_id: id.to_owned(),
            comments: inner.comments.get(id).cloned().unwrap_or_default(),
            realmojis: inner.realmojis.get(id).cloned().unwrap_or_default(),
            engagers: inner.engagers.get(id).cloned().unwrap_or_default(),
        }
    }

    fn apply(self, inner: &mut Inner) {
        match self {
            Self::SessionAuthority { user_id, region } => {
                inner.session_authorities.entry(user_id).or_insert(region);
            }
            Self::User { id, user } => {
                // 持ち主の apply_user（E556）と同じく、検索の覚えは全部を消さず、利用者名・表示名が変わった利用者だけを
                // 差分で当てる。従来（E530）は差分ごとに全部を消していたので、B の受け口では利用者の差分が流れ続ける
                // 5 日目に検索のたびに約 7,000 人分の片の索引を読みロックの中で作り直し（E885 europe1 の search_users
                // 7〜9ms）、捨てる索引を書きロックの中で解放していた（適用 約 5ms）。消えた利用者の古い候補は
                // search_users が利用者の行（有効・同じ利用者名）で落とす
                let mut old_entry = None;
                if let Some(old) = inner.users.remove(&id) {
                    old_entry = inner.by_username.remove(&old.username);
                    if let Some(image_id) = &old.profile_image_id {
                        inner.profile_by_image.remove(image_id);
                    }
                }
                if let Some(user) = user {
                    let entry = UsernameEntry::new(&user);
                    let unchanged = old_entry.as_ref().is_some_and(|old| {
                        old.id == entry.id
                            && old.username_key == entry.username_key
                            && old.display_key == entry.display_key
                    });
                    if !unchanged {
                        inner.search_cache.apply(&user.username, &entry);
                    }
                    inner.by_username.insert(user.username.clone(), entry);
                    if let Some(image_id) = &user.profile_image_id {
                        inner.profile_by_image.insert(image_id.clone(), id.clone());
                    }
                    inner.users.insert(id, Arc::new(user));
                }
            }
            Self::Sessions { user_id, rows } => {
                if let Some(old) = inner.sessions_by_user.remove(&user_id) {
                    for token in old {
                        inner.sessions.remove(&token);
                    }
                }
                let mut tokens = HashSet::new();
                for (token, session) in rows {
                    tokens.insert(token.clone());
                    inner.sessions.insert(token, session);
                }
                // 15b（main、E438 の logout 401）：持ち主の見方より新しい手元のログイン・ログアウトを当て直す
                let confirmed = tokens.clone();
                if !tokens.is_empty() {
                    inner
                        .sessions_by_user
                        .insert(user_id.clone(), tokens.into_iter().collect());
                }
                reapply_pending_sessions(inner, &user_id, &confirmed);
            }
            Self::Window(window) => {
                inner.windows.insert(window.region.clone(), window);
            }
            Self::Date(date) => {
                inner.tracked_dates.insert(date);
            }
            Self::Windows {
                windows,
                dates,
                counts,
            } => {
                inner.windows = windows;
                inner.tracked_dates = dates;
                inner.day_counts = counts.into_iter().collect();
                let active: HashSet<_> = inner.windows.values().map(|w| w.id.clone()).collect();
                let ended: Vec<_> = inner
                    .posts
                    .values()
                    .filter(|p| !active.contains(&p.posting_window_id))
                    .map(|p| p.id.clone())
                    .collect();
                for id in ended {
                    remove_post(inner, &id);
                    inner.engagers.remove(&id);
                    inner.comments.remove(&id);
                    inner.realmojis.remove(&id);
                }
                inner.notifications.retain(|id, _| active.contains(id));
            }
            Self::Counts { author, rows } => {
                inner.run_authors.insert(author.clone());
                inner.day_counts.retain(|(id, _), _| id != &author);
                for (date, count) in rows {
                    inner.day_counts.insert((author.clone(), date), count);
                }
            }
            Self::Relationship {
                a,
                b,
                friend,
                blocked,
                a_follows,
                b_follows,
            } => {
                set_edge(&mut inner.friends, &a, &b, friend);
                set_edge(&mut inner.blocks, &a, &b, blocked);
                set_follow(&mut inner.follows, &a, &b, a_follows);
                set_follow(&mut inner.follows, &b, &a, b_follows);
            }
            Self::Post { id, post, gone } => {
                remove_post(inner, &id);
                if gone {
                    inner.gone_posts.insert(id);
                }
                if let Some(post) = post {
                    insert_post(inner, post);
                }
            }
            Self::Engagement {
                post_id,
                comments,
                realmojis,
                engagers,
            } => {
                inner.comments.insert(post_id.clone(), comments);
                inner.realmojis.insert(post_id.clone(), realmojis);
                inner.run_engaged.insert(post_id.clone());
                inner.engagers.insert(post_id, engagers);
            }
            Self::Notifications { window_id, rows } => {
                inner.notifications.insert(window_id, rows.into_iter().collect());
            }
        }
    }
}

impl OwnerState {
    // Never call outside the Inner write lock: snapshot -> journal is the common lock order.
    pub(super) fn publish(&self, change: impl FnOnce() -> Change) {
        if let Some(journal) = &self.replication {
            journal.publish(change());
        }
    }

    pub(crate) fn journal(&self) -> Option<&Arc<Journal>> {
        self.replication.as_ref()
    }

    pub(crate) fn begin_replication_initialize(&self) {
        self.disabled.store(true, Ordering::Release);
        self.invalidate_image_authorizations();
        if let Some(journal) = &self.replication {
            journal.disable();
        }
    }

    pub(crate) fn replication_batch(&self, cursor: &Cursor, history: bool) -> Option<Batch> {
        let inner = self.inner.read().unwrap();
        if self.disabled.load(Ordering::Acquire) {
            return None;
        }
        self.replication
            .as_ref()?
            .batch(cursor, history, || Snapshot(inner.clone()))
    }

    pub(crate) fn apply_replication(
        &self,
        current: &Cursor,
        batch: Batch,
    ) -> anyhow::Result<Cursor> {
        // Validate the entire envelope before touching data; a gap must never be ACKed.
        batch.validate(current)?;
        let cursor = batch.cursor.clone();
        let mut inner = self.inner.write().unwrap();
        // main 依頼（follow の止まり）：置き換えた古い写し（state 全体）は write lock を放してから捨てる
        let mut replaced = None;
        if let Some(mut snapshot) = batch.snapshot {
            snapshot.0.public_posts.rebuild(&snapshot.0.posts);
            replaced = Some(std::mem::replace(&mut *inner, snapshot.0));
            clear_pending_sessions();
        }
        for (_, change) in batch.changes {
            change.apply(&mut inner);
        }
        self.invalidate_image_authorizations();
        self.disabled.store(false, Ordering::Release);
        self.window_version.send_modify(|v| *v += 1);
        drop(inner);
        drop(replaced);
        Ok(cursor)
    }
}

/// 試験用：DB に繋がない複製の状態（enable_replica と同じく最初の写真まで無効）と、空の写真
#[cfg(test)]
pub(crate) fn replica_state_for_test() -> OwnerState {
    let db = sqlx::postgres::PgPoolOptions::new()
        .connect_lazy("postgres://test-only@127.0.0.1:1/unused")
        .unwrap();
    let state = OwnerState::from_inner(db, Inner::default());
    state.disabled.store(true, Ordering::Release);
    state
}

#[cfg(test)]
pub(crate) fn empty_snapshot_for_test() -> Snapshot {
    Snapshot(Inner::default())
}

#[cfg(test)]
pub(crate) fn session_snapshot_for_test(state: &OwnerState, generation: Option<String>) -> Snapshot {
    let mut inner = state.inner.read().unwrap().clone();
    inner.session_generation = generation;
    Snapshot(inner)
}

#[cfg(test)]
pub(crate) async fn install_test_owner(journal: Arc<Journal>) -> &'static Arc<OwnerState> {
    OWNER.get_or_init(|| async {
        let mut state = replica_state_for_test();
        state.replication = Some(journal);
        Arc::new(state)
    }).await
}

pub(crate) fn raw_owner() -> Option<&'static Arc<OwnerState>> {
    OWNER.get()
}

pub(crate) async fn enable_replica(db: PgPool) -> &'static Arc<OwnerState> {
    OWNER
        .get_or_init(|| async {
            let state = OwnerState::from_inner(db, Inner::default());
            state.disabled.store(true, Ordering::Release);
            Arc::new(state)
        })
        .await
}

// JSON object keys cannot represent (author, date); use pairs only on the wire.
pub(super) mod counts_wire {
    use super::*;
    use serde::{Deserializer, Serializer};
    type DayCounts = crate::fast_map::FastMap<(String, NaiveDate), (i64, i64)>;

    pub fn serialize<S: Serializer>(value: &DayCounts, s: S) -> Result<S::Ok, S::Error> {
        value.iter().collect::<Vec<_>>().serialize(s)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<DayCounts, D::Error> {
        Ok(Vec::<((String, NaiveDate), (i64, i64))>::deserialize(d)?
            .into_iter()
            .collect())
    }
}

/// 15b（main、E438 の logout 401 ×27）：複製が手元で受けたログイン・ログアウトのうち、まだ持ち主の見方に載っていないもの。
/// 持ち主は届いた順に当てて、その利用者の有効なセッションを Sessions の差分で流す。複製がそれを当てると、まだ届いていない
/// 新しい手元のログイン（2 回目以降）が消え、その token の logout・Memories が 401 になっていた。
/// Sessions の差分を当てた後に、これらを順に当て直し、持ち主の見方に載ったものから外す。
/// 記録は時刻つきで持ち、PENDING_SESSION_TTL を過ぎたら当て直さない（持ち主が取り込みを拒んだ・届かなかった記録を
/// いつまでも当て直さない。届けは通常 250ms 前後）。初期化などで写し全体を置き換えたら全部捨てる（セキュリティレビュー）。
type PendingSessions = HashMap<String, Vec<(std::time::Instant, crate::session_log::Record)>>;
static PENDING_SESSIONS: std::sync::LazyLock<std::sync::Mutex<PendingSessions>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(HashMap::new()));
const PENDING_SESSION_TTL: std::time::Duration = std::time::Duration::from_secs(10);

impl OwnerState {
    /// 複製：手元のログイン・ログアウトを写しに当て、持ち主の見方に載るまで覚えておく
    pub fn mirror_local_session(&self, record: crate::session_log::Record) {
        let user_id = match &record {
            crate::session_log::Record::Generation(_) | crate::session_log::Record::Authority { .. } => return,
            crate::session_log::Record::Login { user_id, .. }
            | crate::session_log::Record::Logout { user_id, .. } => user_id.clone(),
        };
        let mut inner = self.inner.write().unwrap();
        inner.apply_session_record(record.clone());
        let mut pending = PENDING_SESSIONS.lock().unwrap();
        if pending.len() >= 100_000 {
            pending.clear();
        }
        pending
            .entry(user_id)
            .or_default()
            .push((std::time::Instant::now(), record));
    }
}

/// 写し全体を置き換えたとき（初期化の snapshot）：覚えている手元の記録を捨てる
fn clear_pending_sessions() {
    PENDING_SESSIONS.lock().unwrap().clear();
}

fn reapply_pending_sessions(inner: &mut Inner, user_id: &str, confirmed: &HashSet<String>) {
    use crate::session_log::Record;
    let mut pending = PENDING_SESSIONS.lock().unwrap();
    let Some(records) = pending.get_mut(user_id) else {
        return;
    };
    // 期限を過ぎた記録は捨てる
    records.retain(|(at, _)| at.elapsed() < PENDING_SESSION_TTL);
    // 先頭から、持ち主の見方に載ったものを外す（ログインは token が載ったら、ログアウトはその前のログインが外れていて
    // token が載っていなければ）。残りは順に当て直す
    while let Some((_, first)) = records.first() {
        let done = match first {
            Record::Generation(_) | Record::Authority { .. } => true,
            Record::Login { token_hash, .. } => confirmed.contains(token_hash),
            Record::Logout { token_hash, .. } => !confirmed.contains(token_hash),
        };
        if !done {
            break;
        }
        records.remove(0);
    }
    for (_, record) in records.iter() {
        inner.apply_session_record(record.clone());
    }
    if records.is_empty() {
        pending.remove(user_id);
    }
}

#[cfg(test)]
mod tests;
