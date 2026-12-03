//! X7（implementer-02。marie673「asia1 だけ初期画像を1ファイルに連結（IOPS 上限）」、ichyo の images.pack）：
//! 初期データの画像本体（約183万枚・約13GB）を1ファイル `images.pack` に連結し、索引 `images.pack.idx` で位置を引いて
//! pread で返す。1枚ごとの個別ファイル（imgcache）は open・fstat・read・close と、183万件の directory の探索で
//! 1枚に複数の IOPS を使う。初期画像は初期化で消えず内容も変わらないので、ファイルは不変（追記も更新もしない）。
//!
//! - 有効化：`ISUREAL_IMAGE_PACK=/home/isucon/webapp/images.pack`（既定なし＝無効）。起動時に索引を読む
//!   （1件 28 バイト、183万件で約51MB）。pack の大きさが索引の記録と違えば使わない（作りかけ・別の pack）。
//! - 索引の形式：先頭 24 バイト（magic `ISUPACK1`、件数 u64 LE、pack の大きさ u64 LE）、続いて件数ぶんの
//!   (画像 ID の UUID u128 LE, offset u64 LE, 長さ u32 LE) を ID の昇順に。二分探索で引く。
//! - 認可は従来どおり image_api が先に決める（署名・閲覧可否・退会）。ここは本体の読み出しだけで、索引に無い ID は
//!   None を返して従来の経路（派生キャッシュ・blob・DB）に任せる。
//! - 作るのは `image-pack` CLI（bin/image-pack.rs）。走行と重ねず、完成（rename）してからアプリを再起動して読む。
//! - 走行中にアップロードされた新しい画像は従来どおり blob サービス（blobs.dat）。この pack には入れない。
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock};

use anyhow::{Context, bail, ensure};
use uuid::Uuid;

use crate::logger;

mod direct;
mod read_pool;
mod read_threads;
mod remote;

/// E1027（P2D）：手元の pack の読みで、いま待ち・実行中の本体のバイト数。asia1 のディスクは 2 日目から最後まで
/// EBS の上限（125MB/秒）に張り付くので、この量が閾値を超えたら asia2 のディスクへ回す（remote の Spill）
static LOCAL_INFLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn local_inflight() -> usize {
    LOCAL_INFLIGHT.load(std::sync::atomic::Ordering::Relaxed)
}

/// 読み終える（または途中でやめる）まで、手元の読みの量に数える
struct LocalInflight(usize);

impl LocalInflight {
    fn new(bytes: usize) -> Self {
        LOCAL_INFLIGHT.fetch_add(bytes, std::sync::atomic::Ordering::Relaxed);
        Self(bytes)
    }
}

impl Drop for LocalInflight {
    fn drop(&mut self) {
        LOCAL_INFLIGHT.fetch_sub(self.0, std::sync::atomic::Ordering::Relaxed);
    }
}

pub const MAGIC: &[u8; 8] = b"ISUPACK1";
pub const HEADER_LEN: usize = 24;
pub const ENTRY_LEN: usize = 28;

/// 索引（メモリ）。3本の配列で 1 件 28 バイト
pub struct Index {
    keys: Vec<u128>,
    offsets: Vec<u64>,
    lens: Vec<u32>,
    pub pack_len: u64,
}

impl Index {
    pub fn len(&self) -> usize {
        self.keys.len()
    }

    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    pub fn lookup(&self, id: u128) -> Option<(u64, u32)> {
        let i = self.keys.binary_search(&id).ok()?;
        Some((self.offsets[i], self.lens[i]))
    }

    /// i 番目（検証用の標本に使う）
    pub fn entry(&self, i: usize) -> Option<(u128, u64, u32)> {
        Some((*self.keys.get(i)?, self.offsets[i], self.lens[i]))
    }

    /// (id, offset, len) から索引を作る。ID 順に並べ、同じ ID は先の記録を残す。offset+len が pack の大きさを超えれば Err
    pub fn build(mut entries: Vec<(u128, u64, u32)>, pack_len: u64) -> anyhow::Result<Self> {
        entries.sort_by_key(|entry| entry.0);
        entries.dedup_by_key(|entry| entry.0);
        let mut index = Index {
            keys: Vec::with_capacity(entries.len()),
            offsets: Vec::with_capacity(entries.len()),
            lens: Vec::with_capacity(entries.len()),
            pack_len,
        };
        for (id, offset, len) in entries {
            ensure!(
                offset
                    .checked_add(u64::from(len))
                    .is_some_and(|end| end <= pack_len),
                "index entry beyond the pack: offset {offset} len {len} pack {pack_len}"
            );
            index.keys.push(id);
            index.offsets.push(offset);
            index.lens.push(len);
        }
        Ok(index)
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER_LEN + self.keys.len() * ENTRY_LEN);
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(&(self.keys.len() as u64).to_le_bytes());
        out.extend_from_slice(&self.pack_len.to_le_bytes());
        for i in 0..self.keys.len() {
            out.extend_from_slice(&self.keys[i].to_le_bytes());
            out.extend_from_slice(&self.offsets[i].to_le_bytes());
            out.extend_from_slice(&self.lens[i].to_le_bytes());
        }
        out
    }

    pub fn decode(bytes: &[u8]) -> anyhow::Result<Self> {
        ensure!(
            bytes.len() >= HEADER_LEN && &bytes[..8] == MAGIC,
            "not an image pack index"
        );
        let count = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
        let pack_len = u64::from_le_bytes(bytes[16..24].try_into().unwrap());
        let count = usize::try_from(count).context("index count")?;
        ensure!(
            bytes.len() == HEADER_LEN + count.checked_mul(ENTRY_LEN).context("index size")?,
            "image pack index is truncated"
        );
        let mut index = Index {
            keys: Vec::with_capacity(count),
            offsets: Vec::with_capacity(count),
            lens: Vec::with_capacity(count),
            pack_len,
        };
        let mut previous: Option<u128> = None;
        for entry in bytes[HEADER_LEN..].as_chunks::<ENTRY_LEN>().0 {
            let id = u128::from_le_bytes(entry[..16].try_into().unwrap());
            let offset = u64::from_le_bytes(entry[16..24].try_into().unwrap());
            let len = u32::from_le_bytes(entry[24..28].try_into().unwrap());
            ensure!(
                previous.is_none_or(|p| p < id),
                "image pack index is not sorted"
            );
            ensure!(
                offset
                    .checked_add(u64::from(len))
                    .is_some_and(|end| end <= pack_len),
                "image pack index entry beyond the pack"
            );
            previous = Some(id);
            index.keys.push(id);
            index.offsets.push(offset);
            index.lens.push(len);
        }
        Ok(index)
    }
}

/// `images.pack` に対する索引ファイルの名前
pub fn index_path(pack: &Path) -> PathBuf {
    let mut name = pack.as_os_str().to_owned();
    name.push(".idx");
    PathBuf::from(name)
}

pub struct Pack {
    file: Arc<File>,
    /// E1027：O_DIRECT で開いた同じ pack（`ISUREAL_IMAGE_PACK_DIRECT=1` のときだけ。ページキャッシュを使わない）
    direct: Option<Arc<File>>,
    index: Index,
}

/// pack の 1 範囲を読む。O_DIRECT が有効ならそれで、無ければ再利用の領域（pool）か従来の pread
fn read_range(
    file: &File,
    direct: Option<&File>,
    pool: Option<&Arc<read_pool::ReadPool>>,
    len: usize,
    offset: u64,
) -> std::io::Result<bytes::Bytes> {
    match (direct, pool) {
        (Some(direct), _) => direct::read(direct, len, offset),
        (None, Some(pool)) => pool.read(file, len, offset),
        (None, None) => read_exact_uninit(file, len, offset).map(bytes::Bytes::from),
    }
}

/// E1027：O_DIRECT の読みが従来の pread と同じバイトを返すかを、開いた pack の上で確かめる。
/// 比べる範囲：索引の先頭・中央・最後の本体、pack の末尾（境界に満たない最後のブロック）、境界をまたぐ約 3MiB。
/// 画像の内容が違えばベンチは FAIL になるので、読み方を変える前に実物で照合する
fn direct_matches(file: &File, direct: &File, index: &Index) -> bool {
    let mut ranges: Vec<(u64, usize)> = [0, index.len() / 2, index.len().saturating_sub(1)]
        .iter()
        .filter_map(|&at| index.entry(at))
        .map(|(_, offset, len)| (offset, len as usize))
        .collect();
    let tail = index.pack_len.min(5000);
    ranges.push((index.pack_len - tail, tail as usize));
    let span = index.pack_len.min(3 * 1024 * 1024 + 7);
    if span > 1 {
        ranges.push((1, (span - 1) as usize));
    }
    ranges.iter().all(|&(offset, len)| {
        match (
            read_exact_uninit(file, len, offset),
            direct::read(direct, len, offset),
        ) {
            (Ok(buffered), Ok(read)) => buffered[..] == read[..],
            _ => false,
        }
    })
}

impl Pack {
    /// pack と索引を開く。大きさが索引の記録と違えば Err
    pub fn open(pack: &Path) -> anyhow::Result<Self> {
        let file = File::open(pack).with_context(|| format!("open {}", pack.display()))?;
        let bytes = std::fs::read(index_path(pack))
            .with_context(|| format!("read {}", index_path(pack).display()))?;
        let index = Index::decode(&bytes)?;
        let actual = file.metadata()?.len();
        ensure!(
            actual == index.pack_len,
            "image pack size {actual} differs from the index {}",
            index.pack_len
        );
        let direct = if direct::enabled() {
            match direct::open(pack) {
                // 起動のたびに、同じ範囲を従来の pread と O_DIRECT の両方で読んで比べる。1 バイトでも違えば使わない
                Ok(direct) if direct_matches(&file, &direct, &index) => {
                    logger::info("image pack reads use O_DIRECT");
                    Some(Arc::new(direct))
                }
                Ok(_) => {
                    logger::error(
                        "image pack O_DIRECT self-check failed; using buffered reads",
                        &"bytes differ from the buffered read",
                    );
                    None
                }
                Err(err) => {
                    logger::error("image pack O_DIRECT open failed; using buffered reads", &err);
                    None
                }
            }
        } else {
            None
        };
        Ok(Self {
            file: Arc::new(file),
            direct,
            index,
        })
    }

    pub fn index(&self) -> &Index {
        &self.index
    }

    pub fn read_at(&self, offset: u64, len: u32) -> std::io::Result<Vec<u8>> {
        read_exact_uninit(&self.file, len as usize, offset)
    }
}

/// E555（E549 の asia1 の最終盤の perf：libc の `rep stos`＝memset 1.21%、isureal-bulk の 1.15%）：pread の前に本体の
/// バッファをゼロで埋めない。確保だけした領域へ直接 pread し、読めた長さだけを有効にする（足りなければ EOF のエラー）。
fn read_exact_uninit(file: &File, len: usize, offset: u64) -> std::io::Result<Vec<u8>> {
    let mut data = Vec::<u8>::with_capacity(len);
    read_exact_into(file, &mut data, len, offset)?;
    Ok(data)
}

fn read_exact_into(file: &File, data: &mut Vec<u8>, len: usize, offset: u64) -> std::io::Result<()> {
    use std::os::fd::AsRawFd;
    data.clear();
    data.reserve(len);
    let mut filled = 0usize;
    while filled < len {
        let at = offset + filled as u64;
        let Ok(at) = libc::off_t::try_from(at) else {
            return Err(std::io::Error::from(std::io::ErrorKind::InvalidInput));
        };
        // SAFETY: 書き込み先は data の確保済みの容量（filled..len）の内側だけ。pread はそこへ最大 len - filled バイトを書く
        let read = unsafe {
            libc::pread(
                file.as_raw_fd(),
                data.as_mut_ptr().add(filled).cast::<libc::c_void>(),
                len - filled,
                at,
            )
        };
        match read {
            0 => return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof)),
            n if n < 0 => {
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::Interrupted {
                    return Err(err);
                }
            }
            n => filled += n as usize,
        }
    }
    // SAFETY: 0..len は上の pread で全部書かれた
    unsafe { data.set_len(len) };
    Ok(())
}

/// 小文字・ハイフン区切りの正規形だけを受ける（perf-1：文字列を確保して比べない。桁の位置と数は parse_str が検査する）
pub fn canonical_uuid(id: &str) -> Option<u128> {
    if id.len() != 36
        || !id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f' | b'-'))
    {
        return None;
    }
    Uuid::parse_str(id).ok().map(|parsed| parsed.as_u128())
}

static PACK: LazyLock<Option<Pack>> = LazyLock::new(|| {
    let path = std::env::var_os("ISUREAL_IMAGE_PACK").filter(|value| !value.is_empty())?;
    match Pack::open(Path::new(&path)) {
        Ok(pack) => {
            logger::info(&format!(
                "image pack ready: {} images, {} bytes",
                pack.index.len(),
                pack.index.pack_len
            ));
            Some(pack)
        }
        Err(err) => {
            logger::error("image pack unavailable", &format!("{err:#}"));
            None
        }
    }
});

/// 延長戦 8：pack 全体を読み取り専用で mmap し、画像 GET の本体を確保・コピーせずに返す。
/// pread の経路は 1 件ごとに「ゼロ埋めした新しいメモリの確保（asia1 の perf で kernel_init_pages・page fault・mi_malloc）→
/// カーネルからのコピー→blocking スレッドへの受け渡し」を払う（1 走行で約 7.7 万件、平均 44KB）。
/// mmap ではページキャッシュを直接指す Bytes を返す。本体のページが全部メモリにあるか mincore で確かめ、
/// あればそのまま返す（スレッドの受け渡しも無い）。無ければ blocking スレッドでページに触れて読み込んでから返す
/// （tokio のワーカーをディスク待ちで止めない）。pack は不変で、作り直しは rename（別の inode）なので、写像は壊れない。
/// `ISUREAL_IMAGE_PACK_MMAP=1` で有効。写像に失敗したら従来の pread。
pub(crate) struct Mapping {
    ptr: *const u8,
    len: usize,
}

impl Mapping {
    /// 写像の全体（読み取り専用。写像が生きている間だけ有効）
    pub(crate) fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

// 読み取り専用の写像で、書き込む経路は無い
unsafe impl Send for Mapping {}
unsafe impl Sync for Mapping {}

impl Drop for Mapping {
    fn drop(&mut self) {
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.len);
        }
    }
}

/// 写像の一部（Bytes の持ち主）。写像の範囲内であることは作るときに確かめる
struct MappedImage {
    map: Arc<Mapping>,
    offset: usize,
    len: usize,
}

impl AsRef<[u8]> for MappedImage {
    fn as_ref(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.map.ptr.add(self.offset), self.len) }
    }
}

/// ページの大きさ（Linux x86 は 4KiB。mincore の先頭はこの倍数でなければならない）
fn page() -> usize {
    static PAGE: LazyLock<usize> = LazyLock::new(|| {
        usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
            .ok()
            .filter(|size| *size > 0)
            .unwrap_or(4096)
    });
    *PAGE
}

impl MappedImage {
    fn new(map: &Arc<Mapping>, offset: u64, len: u32) -> Option<Self> {
        let offset = usize::try_from(offset).ok()?;
        let len = len as usize;
        (offset.checked_add(len)? <= map.len).then(|| Self {
            map: Arc::clone(map),
            offset,
            len,
        })
    }

    /// 本体のページが全部メモリにあるか（mincore）。調べられなければ false（触れて読む側へ）
    fn resident(&self) -> bool {
        if self.len == 0 {
            return true;
        }
        let page = page();
        let start = (self.offset / page) * page;
        let end = self.offset + self.len;
        let pages = (end - start).div_ceil(page);
        let mut vec = [0u8; 64];
        if pages > vec.len() {
            return false;
        }
        let rc = unsafe {
            libc::mincore(
                self.map.ptr.add(start) as *mut libc::c_void,
                end - start,
                vec.as_mut_ptr().cast(),
            )
        };
        rc == 0 && vec[..pages].iter().all(|flag| flag & 1 == 1)
    }

    /// 各ページに 1 回触れて読み込む（blocking スレッドで呼ぶ）
    fn touch(&self) {
        let data = self.as_ref();
        let mut sum = 0u8;
        let mut at = 0;
        let step = page();
        while at < data.len() {
            sum ^= unsafe { std::ptr::read_volatile(data.as_ptr().add(at)) };
            at += step;
        }
        std::hint::black_box(sum);
    }
}

static MAP: LazyLock<Option<Arc<Mapping>>> = LazyLock::new(|| {
    if std::env::var("ISUREAL_IMAGE_PACK_MMAP").as_deref() != Ok("1") {
        return None;
    }
    let pack = PACK.as_ref()?;
    match map_file(&pack.file, pack.index.pack_len) {
        Ok(mapping) => {
            logger::info(&format!("image pack mapped: {} bytes", mapping.len));
            Some(Arc::new(mapping))
        }
        Err(err) => {
            logger::error("image pack mmap failed; using pread", &err);
            None
        }
    }
});

pub(crate) fn map_file(file: &File, len: u64) -> std::io::Result<Mapping> {
    let len = usize::try_from(len)
        .ok()
        .filter(|len| *len > 0)
        .ok_or_else(|| std::io::Error::other("empty or oversized pack"))?;
    let ptr = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            len,
            libc::PROT_READ,
            libc::MAP_SHARED,
            std::os::fd::AsRawFd::as_raw_fd(file),
            0,
        )
    };
    if ptr == libc::MAP_FAILED {
        return Err(std::io::Error::last_os_error());
    }
    Ok(Mapping {
        ptr: ptr as *const u8,
        len,
    })
}

/// 索引に有れば本体を返す。無効・無い ID・読み出しの失敗は None（従来の経路へ）
pub async fn read(image_id: &str) -> Option<bytes::Bytes> {
    if let Some(remote) = remote::configured()
        && let Some(id) = canonical_uuid(image_id)
        && remote.takes_single(id, local_inflight())
        && let Some((_, len)) = PACK.as_ref()?.index.lookup(id)
    {
        let started = std::time::Instant::now();
        if let Some(body) = remote.read(image_id, len).await {
            crate::phase::IMAGE_PACK_REMOTE.since(started);
            return Some(body);
        }
        crate::phase::IMAGE_PACK_REMOTE_FALLBACK.since(started);
    }
    read_local(image_id).await
}

/// Internal pack service: never forward to another pack server.
pub(crate) async fn read_local(image_id: &str) -> Option<bytes::Bytes> {
    let pack = PACK.as_ref()?;
    let (offset, len) = pack.index.lookup(canonical_uuid(image_id)?)?;
    if let Some(map) = MAP.as_ref() {
        let image = MappedImage::new(map, offset, len)?;
        if image.resident() {
            crate::phase::IMAGE_PACK_RESIDENT.record(std::time::Duration::ZERO);
            return Some(bytes::Bytes::from_owner(image));
        }
        let started = std::time::Instant::now();
        let image = tokio::task::spawn_blocking(move || {
            image.touch();
            image
        })
        .await
        .ok()?;
        crate::phase::IMAGE_PACK_FAULT.since(started);
        return Some(bytes::Bytes::from_owner(image));
    }
    let _inflight = LocalInflight::new(len as usize);
    let file = Arc::clone(&pack.file);
    let direct = pack.direct.clone();
    let result = run_read(move || {
        read_range(
            &file,
            direct.as_deref(),
            read_pool::configured(),
            len as usize,
            offset,
        )
    })
    .await?;
    match result {
        Ok(data) => Some(data),
        Err(err) => {
            logger::error("image pack read failed", &err);
            None
        }
    }
}

/// pack の pread を実行する。専用スレッド（`ISUREAL_IMAGE_PACK_READ_THREADS`）が有ればそこで、
/// 無ければ従来どおり枠を取って `spawn_blocking` で。実行できなかったときは None
async fn run_read<T, F>(work: F) -> Option<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    if let Some(threads) = read_threads::configured() {
        let result = threads.run(work).await;
        if result.is_none() {
            logger::error("image pack read task failed", &"read thread unavailable");
        }
        return result;
    }
    let permit = read_permit().await;
    match tokio::task::spawn_blocking(move || {
        let _permit = permit;
        work()
    })
    .await
    {
        Ok(value) => Some(value),
        Err(err) => {
            logger::error("image pack read task failed", &err);
            None
        }
    }
}

/// E675（最終盤の 10 秒で blocking のスレッドが 107→165 本、anon +812MB・mi_commit +1.28GB）：pack の pread は
/// ディスクを待つ間 blocking のスレッドを 1 本ずつ占め、mimalloc はスレッドごとに領域を持つ。
/// `ISUREAL_IMAGE_PACK_READ_CONCURRENCY`（未設定・0 で無制限＝従来）で、同時に走る pack の pread を全実行系で絞る。
/// 枠は blocking のスレッドの中で持ち、要求が途中で切れても読み終えるまで返さない。撤回は env を外す
static READ_PERMITS: LazyLock<Option<Arc<tokio::sync::Semaphore>>> = LazyLock::new(|| {
    let permits = std::env::var("ISUREAL_IMAGE_PACK_READ_CONCURRENCY")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|permits| *permits > 0)?;
    logger::info(&format!("image pack read concurrency: {permits}"));
    Some(Arc::new(tokio::sync::Semaphore::new(permits)))
});

async fn read_permit() -> Option<tokio::sync::OwnedSemaphorePermit> {
    let permits = READ_PERMITS.as_ref()?;
    if let Ok(permit) = Arc::clone(permits).try_acquire_owned() {
        return Some(permit);
    }
    let started = std::time::Instant::now();
    let permit = Arc::clone(permits).acquire_owned().await.ok();
    crate::phase::IMAGE_PACK_READ_WAIT.since(started);
    permit
}

/// I7a：まとめ読みで、隣の領域との間隔がこれ以下なら 1 回の pread に含める（間の本体は読み捨て）。
/// EBS（gp3）は 256KiB までの 1 回の I/O を 1 IOPS と数えるので、小さな間隔を飛ばすより続けて読むほうが安い
const COALESCE_GAP: u64 = 128 * 1024;
/// 1 回の pread の上限（メモリの一時確保の上限）
const COALESCE_MAX: u64 = 8 * 1024 * 1024;

/// pack の位置の順に並んだ (offset, len, 入力の添字) を、まとめて読む範囲（添字の [start, end)）に区切る
fn coalesced_ranges(sorted: &[(u64, u32, usize)]) -> Vec<(usize, usize)> {
    let mut ranges = Vec::new();
    let mut start = 0;
    while start < sorted.len() {
        let range_start = sorted[start].0;
        let mut range_end = range_start + u64::from(sorted[start].1);
        let mut end = start + 1;
        while end < sorted.len() {
            let (offset, len, _) = sorted[end];
            let next_end = range_end.max(offset + u64::from(len));
            if offset > range_end + COALESCE_GAP || next_end - range_start > COALESCE_MAX {
                break;
            }
            range_end = next_end;
            end += 1;
        }
        ranges.push((start, end));
        start = end;
    }
    ranges
}

/// I7a（export）：複数の本体をまとめて読む。索引で引けた ID を pack の位置の順に並べ、隣り合う領域は 1 回の pread に
/// まとめる（#52358：export 778 件が 1 人あたり約 300 枚を imgcache の個別ファイルから読み、asia1 の読み 3,000/秒の
/// 上限に 60 秒張り付いた。pack なら 1 枚 1 回、pack を所有者・作成順に並べれば 1 人分が数回になる）。
/// 戻り値は入力と同じ順。無効・索引に無い・読めない ID は None（呼び出し側が従来の経路で補う）。
/// main（E460 の perf）：まとめて読んだ領域を `Bytes` のまま切り出して返す（1 枚ごとの `to_vec` の複製をしない）
pub async fn read_many(image_ids: &[&str]) -> Vec<Option<bytes::Bytes>> {
    read_many_routed(image_ids, false).await
}

/// E1027（P2D）：「遠隔の export の枠」で受けた export の一括読み。asia2 の pack から読み、失敗・時間切れ・欠けは
/// 手元の pack で補う（応答のバイトは同じ）。遠隔の設定が無ければ手元で読む
pub async fn read_many_spilled(image_ids: &[&str]) -> Vec<Option<bytes::Bytes>> {
    read_many_routed(image_ids, true).await
}

/// E1027（P2D）：今日使える「遠隔の export の枠」（`ISUREAL_IMAGE_PACK_SPILL_EXPORTS`。無い・その日は無効なら None）
pub fn export_spill_permits() -> Option<Arc<tokio::sync::Semaphore>> {
    remote::configured()?.export_spill_permits()
}

async fn read_many_routed(image_ids: &[&str], spilled: bool) -> Vec<Option<bytes::Bytes>> {
    if let Some(remote) = remote::configured()
        && let Some(pack) = PACK.as_ref()
    {
        let found: Vec<_> = image_ids.iter().enumerate().filter_map(|(at, &id)| {
            let key = canonical_uuid(id)?;
            let (_, len) = pack.index.lookup(key)?;
            Some((at, id, len, key))
        }).collect();
        // Keep an export's adjacent images together: splitting interleaved IDs
        // would make both disks read the same coalesced ranges.
        if found
            .first()
            .is_some_and(|entry| spilled || remote.selected_many(entry.3))
        {
            let mut out = vec![None; image_ids.len()];
            let mut start = 0;
            while start < found.len() {
                let mut end = start;
                let mut bytes = 0usize;
                while end < found.len() && end - start < remote::MAX_ITEMS {
                    let len = found[end].2 as usize;
                    if bytes + len > remote::MAX_BYTES { break; }
                    bytes += len;
                    end += 1;
                }
                if start == end {
                    // An unusually large image remains on the local path.
                    start += 1;
                    continue;
                }
                let entries: Vec<_> = found[start..end].iter().map(|entry| (entry.1, entry.2)).collect();
                let started = std::time::Instant::now();
                if let Some(bodies) = remote.read_many(&entries).await {
                    crate::phase::IMAGE_PACK_REMOTE_MANY.since(started);
                    for (entry, body) in found[start..end].iter().zip(bodies) {
                        out[entry.0] = body;
                    }
                } else {
                    crate::phase::IMAGE_PACK_REMOTE_FALLBACK.since(started);
                }
                start = end;
            }
            let missing: Vec<_> = found.iter().filter(|entry| out[entry.0].is_none()).collect();
            if !missing.is_empty() {
                let ids: Vec<_> = missing.iter().map(|entry| entry.1).collect();
                for (entry, body) in missing.into_iter().zip(read_many_local(&ids).await) {
                    out[entry.0] = body;
                }
            }
            return out;
        }
    }
    read_many_local(image_ids).await
}

/// Internal pack service and fallback preserve the existing coalesced pread.
pub(crate) async fn read_many_local(image_ids: &[&str]) -> Vec<Option<bytes::Bytes>> {
    let mut out: Vec<Option<bytes::Bytes>> = vec![None; image_ids.len()];
    let Some(pack) = PACK.as_ref() else {
        return out;
    };
    let mut found: Vec<(u64, u32, usize)> = image_ids
        .iter()
        .enumerate()
        .filter_map(|(i, id)| {
            let (offset, len) = pack.index.lookup(canonical_uuid(id)?)?;
            Some((offset, len, i))
        })
        .collect();
    if found.is_empty() {
        return out;
    }
    found.sort_unstable();
    let _inflight = LocalInflight::new(found.iter().map(|(_, len, _)| *len as usize).sum());
    let file = Arc::clone(&pack.file);
    let direct = pack.direct.clone();
    let pool = read_pool::configured_export().cloned();
    let result = run_read(move || -> std::io::Result<Vec<(usize, bytes::Bytes)>> {
        let mut bodies = Vec::with_capacity(found.len());
        for (start, end) in coalesced_ranges(&found) {
            let range_start = found[start].0;
            let range_end = found[start..end]
                .iter()
                .map(|(offset, len, _)| offset + u64::from(*len))
                .max()
                .unwrap_or(range_start);
            let len = (range_end - range_start) as usize;
            let buffer = read_range(&file, direct.as_deref(), pool.as_ref(), len, range_start)?;
            for &(offset, len, i) in &found[start..end] {
                let from = (offset - range_start) as usize;
                bodies.push((i, buffer.slice(from..from + len as usize)));
            }
        }
        Ok(bodies)
    })
    .await;
    match result {
        Some(Ok(bodies)) => {
            for (i, data) in bodies {
                out[i] = Some(data);
            }
        }
        Some(Err(err)) => logger::error("image pack read failed", &err),
        None => {}
    }
    out
}

/// main（E460 の perf）：pack に有る画像の大きさの合計（export が zip の領域を先に確保するため。無い画像は数えない）
pub fn known_len(image_ids: &[&str]) -> u64 {
    let Some(pack) = PACK.as_ref() else {
        return 0;
    };
    image_ids
        .iter()
        .filter_map(|id| pack.index.lookup(canonical_uuid(id)?))
        .map(|(_, len)| u64::from(len))
        .sum()
}

/// 有効なら索引の件数（phase・起動ログ用）
pub fn loaded_count() -> Option<usize> {
    PACK.as_ref().map(|pack| pack.index.len())
}

/// 検証用：索引だけを読む（アプリの起動なし）
pub fn load_index(pack: &Path) -> anyhow::Result<Index> {
    let bytes = std::fs::read(index_path(pack))?;
    let index = Index::decode(&bytes)?;
    let actual = std::fs::metadata(pack)?.len();
    if actual != index.pack_len {
        bail!(
            "image pack size {actual} differs from the index {}",
            index.pack_len
        );
    }
    Ok(index)
}

#[cfg(test)]
mod tests;
