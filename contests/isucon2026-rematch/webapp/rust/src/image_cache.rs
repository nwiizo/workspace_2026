//! 画像本体のローカルキャッシュ。画像は作成後に内容が変わらないため、ID をキーにディスクへ置く。
//! 閲覧可否・削除・署名の判定は毎回 DB で行い、ここは本体の転送だけを省く。
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};

use bytes::Bytes;
use uuid::Uuid;

/// main 依頼（12:17、runs/analysis/main-request-recent-app.md）：直近の投稿本体をアプリ内メモリに持つ LRU。
/// nocopy（`ISUREAL_IMAGE_CACHE_EXTERNAL=0`）で imgcache に書かない新しい本体の GET を、blob サービスへの HTTP 往復
/// （E139 #51377：loopback の本体コピーで sy 67%）なしに、受けたときの `Bytes` の共有参照から返す。
/// 容量は `ISUREAL_RECENT_BODY_MB`（既定 192、0 で無効）。超えたら最も長く使われていない本体から捨てる。
/// 初期化で空にする（DB から消えた画像の本体を持ち続けない）。
pub struct RecentBodies {
    cap: usize,
    bytes: usize,
    tick: u64,
    map: HashMap<String, RecentBody>,
}

struct RecentBody {
    data: Bytes,
    used: u64,
    retained_bytes: usize,
}

impl RecentBodies {
    pub fn new(cap: usize) -> Self {
        Self {
            cap,
            bytes: 0,
            tick: 0,
            map: HashMap::new(),
        }
    }

    fn touch(&mut self) -> u64 {
        self.tick += 1;
        self.tick
    }

    /// 本体を入れる（`Bytes` の clone＝参照の共有で、本体は複製しない）。無効・容量より大きい本体は入れない
    pub fn insert(&mut self, image_id: &str, data: Bytes) {
        let retained_bytes = data.len();
        self.insert_retained(image_id, data, retained_bytes);
    }

    /// Multipart の slice は元本文全体を保持するため、画像だけでなくその長さで容量を数える。
    pub fn insert_retained(&mut self, image_id: &str, data: Bytes, retained_bytes: usize) {
        let retained_bytes = retained_bytes.max(data.len());
        if self.cap == 0 || retained_bytes > self.cap {
            return;
        }
        if let Some(old) = self.map.remove(image_id) {
            self.bytes -= old.retained_bytes;
        }
        while retained_bytes > self.cap - self.bytes {
            let Some(oldest) = self
                .map
                .iter()
                .min_by_key(|(_, body)| body.used)
                .map(|(id, _)| id.clone())
            else {
                break;
            };
            if let Some(old) = self.map.remove(&oldest) {
                self.bytes -= old.retained_bytes;
            }
        }
        self.bytes += retained_bytes;
        let used = self.touch();
        self.map.insert(image_id.to_owned(), RecentBody { data, used, retained_bytes });
    }

    pub fn get(&mut self, image_id: &str) -> Option<Bytes> {
        let tick = self.touch();
        let body = self.map.get_mut(image_id)?;
        body.used = tick;
        Some(body.data.clone())
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.bytes = 0;
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.map.is_empty()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    /// 容量（0 は無効）
    pub fn cap(&self) -> usize {
        self.cap
    }
}

static RECENT: LazyLock<Mutex<RecentBodies>> = LazyLock::new(|| {
    let mb: usize = std::env::var("ISUREAL_RECENT_BODY_MB")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(192);
    Mutex::new(RecentBodies::new(mb.saturating_mul(1024 * 1024)))
});

/// 直近の本体のメモリが有効か（`ISUREAL_RECENT_BODY_MB` が正）
pub fn recent_enabled() -> bool {
    RECENT.lock().unwrap().cap > 0
}

/// 直近の本体を覚える（nocopy で imgcache に書かなかった本体だけ。複製ありの本体は imgcache（X-Accel）が返す）
fn remember_recent(image_id: &str, data: &Bytes, retained_bytes: usize) {
    RECENT.lock().unwrap().insert_retained(image_id, data.clone(), retained_bytes);
}

/// 直近の本体をメモリから引く（当たれば `Bytes` の共有参照）
pub fn recent(image_id: &str) -> Option<Bytes> {
    RECENT.lock().unwrap().get(image_id)
}

/// census：直近の本体の件数とバイト数
pub fn recent_census() -> (usize, usize) {
    let recent = RECENT.lock().unwrap();
    (recent.len(), recent.bytes())
}

/// 直近の本体のメモリを空にする（初期化）
pub fn clear_recent() {
    RECENT.lock().unwrap().clear();
}

/// 初期化中のDBを孤児判定に使わないための、Cleanupとの共通フェンス。
pub const CLEANUP_LOCK_ID: i64 = 20261108022810;

#[allow(clippy::unnecessary_cast)] // statvfsの整数幅はLinuxとDarwinで異なる。
pub fn available_bytes(directory: &std::path::Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(directory.as_os_str().as_bytes()).ok()?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: path is NUL terminated and stats points to writable statvfs storage.
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: statvfs initialized stats on success.
    let stats = unsafe { stats.assume_init() };
    Some((stats.f_bavail as u64).saturating_mul(stats.f_frsize as u64))
}

static MIN_FREE_BYTES: LazyLock<u64> = LazyLock::new(|| {
    std::env::var("ISUREAL_IMAGE_CACHE_MIN_FREE_BYTES")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(4 * 1024 * 1024 * 1024)
});

static CACHE_DIR: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
    let dir = PathBuf::from(
        std::env::var("ISUREAL_IMAGE_CACHE_DIR").unwrap_or_else(|_| "../imgcache".to_owned()),
    );
    std::fs::create_dir_all(&dir).ok().map(|_| dir)
});

fn path_for(image_id: &str) -> Option<PathBuf> {
    let valid = !image_id.is_empty()
        && image_id.len() <= 64
        && image_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-');
    if !valid {
        return None;
    }
    CACHE_DIR.as_ref().map(|dir| dir.join(image_id))
}

pub async fn read(image_id: &str) -> Option<Vec<u8>> {
    // 直近の本体（nocopy で imgcache に無い）はメモリから（エクスポートと X5 の直接返却）
    if let Some(data) = recent(image_id) {
        return Some(data.to_vec());
    }
    // blob にだけ置いた本体は派生キャッシュに書いていないので、fs を引いても必ず無い（結果は同じ）
    if *SKIP_EXTERNAL_FS && !caches_external() && uploaded_externally(image_id) {
        crate::phase::IMAGE_CACHE_FS_SKIP.record(std::time::Duration::ZERO);
        return None;
    }
    let path = path_for(image_id)?;
    let started = std::time::Instant::now();
    let data = tokio::fs::read(path).await.ok();
    crate::phase::IMAGE_CACHE_FS_READ.since(started);
    data
}

/// E677：最終盤に isureal-bulk の blocking のスレッドが 77 本まで増えた（pack の pread の枠 32 の外）。export は pack に無い
/// 投稿ごとに `tokio::fs::read`（1 件ごとに spawn_blocking）を並行に出すが、CACHE_EXTERNAL=0 の走行中アップロードは
/// imgcache に無く必ず ENOENT。`ISUREAL_IMAGE_CACHE_SKIP_EXTERNAL_FS=1` でその読みを省く（既定は従来どおり、撤回は env を外す）
static SKIP_EXTERNAL_FS: LazyLock<bool> =
    LazyLock::new(|| std::env::var("ISUREAL_IMAGE_CACHE_SKIP_EXTERNAL_FS").as_deref() == Ok("1"));

/// `ISUREAL_IMAGE_CACHE_WRITE=0` なら書かない（asia2 の N9 のプロセス：DB が同じホストにあり、
/// 初期データの画像を書き続けるとディスクが埋まる）
static WRITE_ENABLED: LazyLock<bool> =
    LazyLock::new(|| std::env::var("ISUREAL_IMAGE_CACHE_WRITE").as_deref() != Ok("0"));

/// 走行中にアップロードされた画像の ID。初期化で DB から消えるので、キャッシュも初期化の後に消す
/// （消さないと走行ごとに約1GB ずつディスクに残る）
static UPLOADED: LazyLock<std::sync::Mutex<Vec<String>>> =
    LazyLock::new(|| std::sync::Mutex::new(Vec::new()));

/// nocopy で複製を省いた（＝blob サービスにだけ本体がある）この走行のアップロードの ID。#51377 では imgcache に無い初期画像の
/// GET 3,948 回が blob サービスへ無駄に1往復（404）してから PG に落ちていた。ここに無い ID は blob を引かずに PG へ進む。
/// 再起動で空になるが、その場合は PG の行（blob_external）経由で blob から読むので結果は変わらない。初期化で空にする
static EXTERNAL_IDS: LazyLock<Mutex<std::collections::HashSet<String>>> =
    LazyLock::new(|| Mutex::new(std::collections::HashSet::new()));

/// この走行で blob サービスにだけ本体を置いた ID か（nocopy のときの blob 読みの前の確認）
pub fn uploaded_externally(image_id: &str) -> bool {
    EXTERNAL_IDS.lock().unwrap().contains(image_id)
}

/// 走行中にアップロードした画像の ID をディスクにも残す（キャッシュの外、`<cache>/../imgcache-uploaded.log`）。
/// 配布でプロセスを再起動するとメモリの一覧を失い、走行ごと約2GB の孤児が残って空きが下限（4GiB）を割り、
/// キャッシュの書き込みが止まった（R01、05:03 asia1 空き4,066MiB）。初期化でこのファイルの分も消す。
static UPLOADED_LOG: LazyLock<Option<PathBuf>> = LazyLock::new(|| {
    CACHE_DIR.as_ref().and_then(|dir| {
        dir.parent()
            .map(|parent| parent.join("imgcache-uploaded.log"))
    })
});

async fn append_uploaded_log(image_id: &str) {
    use tokio::io::AsyncWriteExt;
    let Some(log) = UPLOADED_LOG.as_ref() else {
        return;
    };
    if let Ok(mut file) = tokio::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
        .await
    {
        let _ = file.write_all(format!("{image_id}\n").as_bytes()).await;
    }
}

/// `ISUREAL_IMAGE_CACHE_EXTERNAL=0`：blob サービスに置いた本体（走行中のアップロード）は派生キャッシュに書かない。
/// #51096 の asia1 は終盤に vmstat b 9〜20・wa 15〜43%・bo 20〜94MB/s でディスクに詰まり、書き込みの約半分は
/// blobs.dat に書いた本体を imgcache へもう一度書く分（約 2.5GB/走行）だった。無効なら、その本体の GET は app が
/// blob サービスから読んで返す（直近の追記はページキャッシュに当たりやすい）。初期データの本体（PG）は従来どおり書く
static CACHE_EXTERNAL: LazyLock<bool> =
    LazyLock::new(|| std::env::var("ISUREAL_IMAGE_CACHE_EXTERNAL").as_deref() != Ok("0"));

/// blob サービスに置いた本体を派生キャッシュに書くか
pub fn caches_external() -> bool {
    *CACHE_EXTERNAL
}

/// EB and post-restart reads have no upload-time EXTERNAL_IDS entry. Keep the
/// SQL storage flag through the cold read so nocopy can also cover these bodies.
static EXTERNAL_READ_LRU: LazyLock<bool> = LazyLock::new(|| {
    std::env::var("ISUREAL_IMAGE_CACHE_EXTERNAL_READ_LRU").as_deref() == Ok("1")
});

pub fn external_reads_to_memory() -> bool {
    *EXTERNAL_READ_LRU && !*CACHE_EXTERNAL
}

/// Called only after normal image authorization and a successful body read.
/// Uses the existing bounded LRU; eviction falls back to the durable blob.
pub fn remember_external_read(image_id: &str, data: &Bytes) {
    if *WRITE_ENABLED {
        remember_recent(image_id, data, data.len());
        EXTERNAL_IDS.lock().unwrap().insert(image_id.to_owned());
    }
}

/// 依頼（案 7）：EB の投稿（本体は asia2 の blob と受け口にだけある）の ID を、参照の commit の後に EXTERNAL_IDS へ入れる。
/// 最初の画像 GET が fs の探索（ENOENT）と image_directory の SQL を通らず、blob（asia2→受け口）へ進む。
/// 見つからなければ従来の SQL へ落ちるので結果は同じ。`ISUREAL_EB_EXTERNAL_IDS=1` のときだけ。初期化（purge_uploaded）で空になる
pub fn mark_edge_body_external(image_id: &str) {
    static ON: LazyLock<bool> =
        LazyLock::new(|| std::env::var("ISUREAL_EB_EXTERNAL_IDS").as_deref() == Ok("1"));
    if *ON && *WRITE_ENABLED {
        EXTERNAL_IDS.lock().unwrap().insert(image_id.to_owned());
    }
}

/// アップロードの画像を書き、初期化で消すために覚える
pub async fn write_uploaded(image_id: &str, data: &Bytes, retained_bytes: usize) {
    if !*WRITE_ENABLED {
        return;
    }
    // blob 構成で外部本体を書かない設定なら、アップロードの複製も書かない。GET は直近の本体のメモリ（RECENT_BODY_MB）、
    // 外れたら blob サービスから返す
    if !*CACHE_EXTERNAL && crate::image_blob::writes_external() {
        remember_recent(image_id, data, retained_bytes);
        EXTERNAL_IDS.lock().unwrap().insert(image_id.to_owned());
        return;
    }
    write(image_id, data).await;
    UPLOADED.lock().unwrap().push(image_id.to_owned());
    append_uploaded_log(image_id).await;
}

/// 初期化の後に、走行中にアップロードされた画像のキャッシュを消す（再起動前の走行の分もファイルから）
pub async fn purge_uploaded() {
    clear_recent();
    EXTERNAL_IDS.lock().unwrap().clear();
    let mut ids = std::mem::take(&mut *UPLOADED.lock().unwrap());
    if let Some(log) = UPLOADED_LOG.as_ref()
        && let Ok(text) = tokio::fs::read_to_string(log).await
    {
        ids.extend(text.lines().map(str::to_owned));
        let _ = tokio::fs::remove_file(log).await;
    }
    for id in ids {
        if let Some(path) = path_for(&id) {
            let _ = tokio::fs::remove_file(path).await;
        }
    }
}

/// 一時ファイルに書いてから rename し、別プロセスが途中の内容を読まないようにする。失敗は無視する。
pub async fn write(image_id: &str, data: &[u8]) {
    if !*WRITE_ENABLED {
        return;
    }
    let Some(path) = path_for(image_id) else {
        return;
    };
    // 派生cacheでDB・耐久blob・nginx一時領域の空きを使い切らない。
    if !available_bytes(path.parent().unwrap())
        .is_some_and(|free| free.saturating_sub(data.len() as u64) >= *MIN_FREE_BYTES)
    {
        return;
    }
    let tmp = path.with_extension(format!("tmp-{}", Uuid::new_v4()));
    if tokio::fs::write(&tmp, data).await.is_err() || tokio::fs::rename(&tmp, &path).await.is_err()
    {
        let _ = tokio::fs::remove_file(&tmp).await;
    }
}

/// キャッシュ済みなら nginx の内部 location（`/_imgcache/<ID>`）の URI を返す。
/// nginx が `X-Accel-Redirect` で本体を返すので、アプリは本体を読まない。
pub async fn accel_uri(image_id: &str) -> Option<String> {
    let path = path_for(image_id)?;
    tokio::fs::metadata(&path)
        .await
        .ok()
        .filter(|meta| meta.is_file())
        .map(|_| format!("/_imgcache/{image_id}"))
}

#[cfg(test)]
mod recent_tests {
    use super::RecentBodies;
    use bytes::Bytes;

    fn body(len: usize, fill: u8) -> Bytes {
        Bytes::from(vec![fill; len])
    }

    #[test]
    fn evicts_the_least_recently_used_body_when_over_capacity() {
        let mut recent = RecentBodies::new(300);
        recent.insert("a", body(100, 1));
        recent.insert("b", body(100, 2));
        recent.insert("c", body(100, 3));
        assert_eq!((recent.len(), recent.bytes()), (3, 300));
        // a を使ったので、次に捨てられるのは b
        assert_eq!(recent.get("a").map(|d| d[0]), Some(1));
        recent.insert("d", body(100, 4));
        assert_eq!(recent.len(), 3);
        assert!(recent.get("b").is_none());
        assert_eq!(recent.get("a").map(|d| d[0]), Some(1));
        assert_eq!(recent.get("d").map(|d| d[0]), Some(4));
        // 同じ ID の入れ直しは容量を二重に数えない
        recent.insert("d", body(150, 5));
        assert_eq!(recent.get("d").map(|d| d.len()), Some(150));
        assert!(recent.bytes() <= 300);
    }

    #[test]
    fn zero_capacity_stores_nothing() {
        let mut recent = RecentBodies::new(0);
        recent.insert("a", body(10, 1));
        assert!(recent.get("a").is_none());
        assert!(recent.is_empty());
        assert_eq!(recent.bytes(), 0);
    }

    #[test]
    fn retained_size_controls_lru_eviction_replacement_and_clear() {
        let mut recent = RecentBodies::new(300);
        recent.insert_retained("a", body(10, 1), 100);
        recent.insert_retained("b", body(10, 2), 100);
        recent.insert_retained("c", body(10, 3), 100);
        assert_eq!((recent.len(), recent.bytes()), (3, 300));
        assert_eq!(recent.get("a").unwrap()[0], 1);
        recent.insert_retained("d", body(10, 4), 100);
        assert!(recent.get("b").is_none());
        assert_eq!(recent.bytes(), 300);
        recent.insert_retained("d", body(10, 5), 150);
        assert!(recent.get("c").is_none());
        assert_eq!((recent.len(), recent.bytes()), (2, 250));
        recent.insert_retained("d", body(10, 6), 20);
        assert_eq!(recent.bytes(), 120);
        // The accounting hint cannot hide the visible payload, either.
        recent.insert_retained("e", body(180, 7), 0);
        assert_eq!(recent.bytes(), 300);
        recent.insert_retained("oversized", body(1, 8), 301);
        assert!(recent.get("oversized").is_none());
        assert_eq!(recent.bytes(), 300);
        recent.clear();
        assert_eq!((recent.len(), recent.bytes()), (0, 0));
    }

    #[test]
    fn oversized_body_is_skipped_and_clear_empties_the_cache() {
        let mut recent = RecentBodies::new(100);
        recent.insert("big", body(101, 1));
        assert!(recent.get("big").is_none());
        recent.insert("fits", body(100, 2));
        assert_eq!(recent.get("fits").map(|d| d.len()), Some(100));
        // 共有参照なので本体は複製されない
        let shared = recent.get("fits").unwrap();
        assert_eq!(shared.as_ptr(), recent.get("fits").unwrap().as_ptr());
        recent.clear();
        assert!(recent.get("fits").is_none());
        assert_eq!((recent.len(), recent.bytes()), (0, 0));
    }
}
