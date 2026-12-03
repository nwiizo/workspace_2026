//! A7 の画像本体を、単一ファイル `blobs.dat` への追記と、まとめた1回のデータ同期（グループコミット）で耐久化する。
//!
//! 出典: ichyo/isucon2026-public b7213c7 `webapp-rs/src/blobs.rs` 52-152 行（`BlobStore::open` の同期専用スレッドと
//! `put` の「pwrite で追記 → 書き込み済み番号を通知 → 同期済み番号が自分の番号に届くまで待って返す」）。
//! 出典との差:
//! - 同期に失敗したら同期済み番号を進めない（出典 100-104 行は失敗を表示して進める）。store を使用不能にし、待っている
//!   要求とその後の要求を全て失敗させる。呼び出し側（PUT）は 500 を返し、app は PG の参照を commit しない。
//! - 鍵は乱数 u64 ではなく画像 ID（UUID）。id→(off,len) は起動時にファイルを走査して作る（PG の構造は変えない）。
//! - 記録の頭に本体の検査値を持ち、起動時の走査で書きかけの末尾（未同期で一部だけ残ったもの）を見つけて切り詰める。
//!   書き込みは store の lock の下で番号順・位置順に行うので、同期済みの記録の後ろに未同期の記録しか来ない。
//! - 初期化の GC は、PG から参照されている記録が無いときだけファイルを空にする（出典の epoch 切り替えの代わり）。
//! - 複製・遠隔取得（出典の BlobCache・BlobNet）は取り込まない。
use std::collections::{HashMap, HashSet};
use std::fs::{File, OpenOptions};
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use anyhow::{Context as _, bail, ensure};
use bytes::Bytes;
use tokio::sync::watch;
use uuid::Uuid;

const MAGIC: &[u8; 4] = b"IRB1";
/// magic(4) + id(16) + len(u32) + checksum(u64)
const HDR: usize = 32;
pub const FILE_NAME: &str = "blobs.dat";

#[derive(Clone, Copy)]
struct Entry {
    off: u64,
    len: u32,
    /// 0 は起動時の走査で読んだ（open で同期済みの）記録
    lsn: u64,
}

struct State {
    end: u64,
    lsn: u64,
    index: HashMap<Uuid, Entry>,
}

#[derive(Clone, Copy, Default)]
struct Synced {
    lsn: u64,
    failed: bool,
}

/// E110（main 依頼2）：同期の 1 秒ごとの集計（sync thread だけが触る）
struct Window {
    started: std::time::Instant,
    syncs: u64,
    records: u64,
    total_us: u64,
    max_us: u64,
}

impl Window {
    fn new() -> Self {
        Self {
            started: std::time::Instant::now(),
            syncs: 0,
            records: 0,
            total_us: 0,
            max_us: 0,
        }
    }

    fn add(&mut self, records: u64, us: u64) {
        self.syncs += 1;
        self.records += records;
        self.total_us += us;
        self.max_us = self.max_us.max(us);
    }

    /// 1 秒以上たっていれば `blob_sync ...` の行を返して窓を始め直す。`extra` は（書き込み済みで未同期の記録数, 追記した bytes の累計）
    fn take_line(&mut self, extra: impl FnOnce() -> (u64, u64)) -> Option<String> {
        if self.syncs == 0 || self.started.elapsed() < std::time::Duration::from_secs(1) {
            return None;
        }
        let (pending, written_bytes) = extra();
        let line = format!(
            "blob_sync syncs={} records={} per_sync={:.1} mean_ms={:.1} max_ms={:.1} pending={pending} written_bytes={written_bytes}",
            self.syncs,
            self.records,
            self.records as f64 / self.syncs as f64,
            self.total_us as f64 / self.syncs as f64 / 1000.0,
            self.max_us as f64 / 1000.0,
        );
        *self = Self::new();
        Some(line)
    }
}

pub struct AppendStore {
    file: Arc<File>,
    /// 旧形式（1枚ごとの個別ファイル）の置き場所。同じ directory
    legacy: PathBuf,
    state: Mutex<State>,
    written: Arc<(Mutex<u64>, Condvar)>,
    synced: watch::Sender<Synced>,
    /// 試験用：次のデータ同期を失敗させる
    fail_next_sync: Arc<AtomicBool>,
    /// 試験・観測用：データ同期の回数
    syncs: Arc<AtomicU64>,
    /// E110（main 依頼3）：追記（500KB の pwrite）を直列にする。`state` の Mutex は索引と位置の予約だけに使い、
    /// HEAD（contains）と GET が書き込み（ダーティページの絞りで数十 ms 止まり得る）の間待たないようにする。
    /// 初期化の GC（collect）もこのロックを取り、E105 で勧告ロックの外に出た PUT と同時に切り詰めない
    writer: Mutex<()>,
    /// E110（main 依頼2）：同期の実測。所要（µs）の合計・最大、同期した記録数、追記した bytes。sync thread が 1 秒ごとに
    /// `blob_sync ...` を journal に出す
    sync_total_us: Arc<AtomicU64>,
    sync_max_us: Arc<AtomicU64>,
    sync_records: Arc<AtomicU64>,
    written_bytes: Arc<AtomicU64>,
    /// `ISUREAL_BLOB_EARLY_WRITEBACK=1`（Linux）：追記の直後に sync_file_range(SYNC_FILE_RANGE_WRITE) で書き出しを始め、
    /// 後の fdatasync が待つダーティページを減らす。耐久の判定は従来どおり fdatasync の完了
    early_writeback: bool,
    /// implementer recent：直近に追記した本体のメモリ（`ISUREAL_BLOB_RECENT_MB`、既定 0＝無効）。asia1 は書き込み 5GB/走行で
    /// ページキャッシュが 1〜1.5GB しか残らず、新しい本体の GET がディスク読みに落ちる（#51096 bi 40〜50MB/s）。
    /// 同期済みの本体だけを入れ、容量を超えたら古い順に捨てる。初期化の GC で空にする
    recent: Mutex<Recent>,
}

/// 直近の本体のメモリ（容量は bytes、古い順に捨てる）
struct Recent {
    cap: usize,
    bytes: usize,
    map: HashMap<Uuid, Bytes>,
    order: std::collections::VecDeque<Uuid>,
}

impl Recent {
    fn from_env() -> Self {
        let cap = std::env::var("ISUREAL_BLOB_RECENT_MB")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0)
            .saturating_mul(1024 * 1024);
        Self {
            cap,
            bytes: 0,
            map: HashMap::new(),
            order: std::collections::VecDeque::new(),
        }
    }

    fn insert(&mut self, id: Uuid, data: Bytes) {
        if self.cap == 0 || data.len() > self.cap || self.map.contains_key(&id) {
            return;
        }
        while self.bytes + data.len() > self.cap {
            let Some(old) = self.order.pop_front() else {
                break;
            };
            if let Some(removed) = self.map.remove(&old) {
                self.bytes -= removed.len();
            }
        }
        self.bytes += data.len();
        self.order.push_back(id);
        self.map.insert(id, data);
    }

    fn get(&self, id: &Uuid) -> Option<Bytes> {
        self.map.get(id).cloned()
    }

    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
        self.bytes = 0;
    }
}

/// 追記した範囲の書き出しを始める（待たない）。失敗は無視する：耐久は fdatasync で決める
#[cfg(target_os = "linux")]
fn start_writeback(file: &File, off: u64, len: u64) {
    use std::os::fd::AsRawFd;
    let (Ok(off), Ok(len)) = (libc::off64_t::try_from(off), libc::off64_t::try_from(len)) else {
        return;
    };
    // SAFETY: sync_file_range only takes an open descriptor and a range; it has no memory-safety preconditions.
    unsafe {
        libc::sync_file_range(file.as_raw_fd(), off, len, libc::SYNC_FILE_RANGE_WRITE);
    }
}

#[cfg(not(target_os = "linux"))]
fn start_writeback(_file: &File, _off: u64, _len: u64) {}

/// 書きかけ（ページ単位で一部だけ永続化した記録）を見分ける軽い検査値。暗号強度は要らない。
fn checksum(data: &[u8]) -> u64 {
    const PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = 0x9e37_79b9_7f4a_7c15 ^ data.len() as u64;
    let (words, rest) = data.as_chunks::<8>();
    for word in words {
        hash = (hash ^ u64::from_le_bytes(*word))
            .wrapping_mul(PRIME)
            .rotate_left(29);
    }
    for &byte in rest {
        hash = (hash ^ u64::from(byte)).wrapping_mul(PRIME);
    }
    hash
}

fn header(id: &Uuid, data: &[u8]) -> [u8; HDR] {
    let mut out = [0u8; HDR];
    out[..4].copy_from_slice(MAGIC);
    out[4..20].copy_from_slice(id.as_bytes());
    out[20..24].copy_from_slice(&(data.len() as u32).to_le_bytes());
    out[24..32].copy_from_slice(&checksum(data).to_le_bytes());
    out
}

/// (id, len, checksum)。magic が違えば None
fn parse_header(buf: &[u8]) -> Option<(Uuid, u32, u64)> {
    if buf.len() < HDR || &buf[..4] != MAGIC {
        return None;
    }
    Some((
        Uuid::from_bytes(buf[4..20].try_into().ok()?),
        u32::from_le_bytes(buf[20..24].try_into().ok()?),
        u64::from_le_bytes(buf[24..32].try_into().ok()?),
    ))
}

/// 先頭から記録を検査し、最初の不正な記録の位置（＝有効な末尾）と索引を返す。後の記録ほど新しい。
fn scan(file: &File, max_body: usize) -> std::io::Result<(u64, HashMap<Uuid, Entry>)> {
    let size = file.metadata()?.len();
    let mut index = HashMap::new();
    let mut off = 0u64;
    let mut head = [0u8; HDR];
    let mut body = Vec::new();
    while size - off >= HDR as u64 {
        file.read_exact_at(&mut head, off)?;
        let Some((id, len, sum)) = parse_header(&head) else {
            break;
        };
        let end = off + HDR as u64 + u64::from(len);
        if len as usize > max_body || end > size {
            break;
        }
        body.resize(len as usize, 0);
        file.read_exact_at(&mut body, off + HDR as u64)?;
        if checksum(&body) != sum {
            break;
        }
        index.insert(id, Entry { off, len, lsn: 0 });
        off = end;
    }
    Ok((off, index))
}

impl AppendStore {
    /// `directory/blobs.dat` を開き、書きかけの末尾を切り詰めて同期し、同期専用スレッドを起こす。ブロッキング。
    pub fn open(directory: &Path, max_body: usize) -> anyhow::Result<Arc<AppendStore>> {
        std::fs::create_dir_all(directory)?;
        let path = directory.join(FILE_NAME);
        let created = !path.exists();
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(&path)?;
        if created {
            // 新しい目録の項目を耐久化する（以後の追記は fdatasync だけでよい）
            File::open(directory)?.sync_all()?;
        }
        let (end, index) = scan(&file, max_body)?;
        let size = file.metadata()?.len();
        if end < size {
            eprintln!(
                "blob append store: truncating unacknowledged tail {} bytes at offset {end}",
                size - end
            );
            file.set_len(end)?;
        }
        // 走査で読んだ記録（停止前に未同期だった可能性がある）もここで同期済みにする
        file.sync_all()?;
        let store = Arc::new(AppendStore {
            file: Arc::new(file),
            legacy: directory.to_owned(),
            state: Mutex::new(State { end, lsn: 0, index }),
            written: Arc::new((Mutex::new(0), Condvar::new())),
            synced: watch::channel(Synced::default()).0,
            fail_next_sync: Arc::new(AtomicBool::new(false)),
            syncs: Arc::new(AtomicU64::new(0)),
            writer: Mutex::new(()),
            sync_total_us: Arc::new(AtomicU64::new(0)),
            sync_max_us: Arc::new(AtomicU64::new(0)),
            sync_records: Arc::new(AtomicU64::new(0)),
            written_bytes: Arc::new(AtomicU64::new(0)),
            early_writeback: std::env::var("ISUREAL_BLOB_EARLY_WRITEBACK").as_deref() == Ok("1"),
            recent: Mutex::new(Recent::from_env()),
        });
        store.spawn_sync_thread()?;
        Ok(store)
    }

    fn spawn_sync_thread(&self) -> std::io::Result<()> {
        let file = Arc::clone(&self.file);
        let written = Arc::clone(&self.written);
        let synced = self.synced.clone();
        let fail_next_sync = Arc::clone(&self.fail_next_sync);
        let syncs = Arc::clone(&self.syncs);
        let sync_total_us = Arc::clone(&self.sync_total_us);
        let sync_max_us = Arc::clone(&self.sync_max_us);
        let sync_records = Arc::clone(&self.sync_records);
        let written_bytes = Arc::clone(&self.written_bytes);
        // E282（asia2）：最初の未同期の記録を見てから、この時間だけ追記を待ってから fdatasync する（グループコミット）。
        // asia2 では blob の fdatasync が 100〜150 回/秒（1 回 5〜17ms）で、同じディスクの PG の WAL fsync と競合する
        // （pg の待ち 1 位が WALWrite）。応答は従来どおり fdatasync の完了後なので耐久性は変わらない。既定 0＝従来どおり
        let group_delay = std::env::var("ISUREAL_BLOB_SYNC_DELAY_US")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .map(std::time::Duration::from_micros)
            .unwrap_or_default();
        std::thread::Builder::new()
            .name("blob-sync".into())
            .spawn(move || {
                let mut done = 0u64;
                // E110（main 依頼2）：1 秒ごとの窓で 回数・記録数・所要（平均・最大）・残り（書き込み済みで未同期）を出す
                let mut window = Window::new();
                loop {
                    let target = {
                        let (lock, ready) = &*written;
                        let mut value = lock.lock().unwrap();
                        while *value <= done {
                            value = ready.wait(value).unwrap();
                        }
                        if !group_delay.is_zero() {
                            let deadline = std::time::Instant::now() + group_delay;
                            loop {
                                let now = std::time::Instant::now();
                                if now >= deadline {
                                    break;
                                }
                                value = ready.wait_timeout(value, deadline - now).unwrap().0;
                            }
                        }
                        *value
                    };
                    let started = std::time::Instant::now();
                    let result = if fail_next_sync.swap(false, Ordering::SeqCst) {
                        Err(std::io::Error::other("injected sync failure"))
                    } else if *NO_SYNC {
                        // 延長戦 D3（利用者の指示「耐久性の制約は無視してよい」）：同期を省き、書き込み済みとして扱う
                        Ok(())
                    } else {
                        file.sync_data()
                    };
                    let elapsed = started.elapsed();
                    let us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
                    syncs.fetch_add(1, Ordering::Relaxed);
                    sync_total_us.fetch_add(us, Ordering::Relaxed);
                    sync_max_us.fetch_max(us, Ordering::Relaxed);
                    sync_records.fetch_add(target - done, Ordering::Relaxed);
                    if let Err(err) = result {
                        // fsync の失敗後はページキャッシュの内容が残っても耐久と言えない。番号を進めず、以後を全て失敗させる
                        eprintln!("blob append store: sync failed, store disabled: {err}");
                        synced.send_modify(|state| state.failed = true);
                        return;
                    }
                    window.add(target - done, us);
                    done = target;
                    synced.send_modify(|state| state.lsn = target);
                    if let Some(line) = window.take_line(|| {
                        let pending = *written.0.lock().unwrap() - done;
                        (pending, written_bytes.load(Ordering::Relaxed))
                    }) {
                        crate::logger::info(&line);
                    }
                }
            })?;
        Ok(())
    }

    fn failed(&self) -> bool {
        self.synced.borrow().failed
    }

    /// 追記して番号を返す。同じ ID・同じ本体なら追記せず元の記録の番号を返す（再試行の冪等）。ブロッキング。
    fn append(&self, id: Uuid, data: &[u8]) -> anyhow::Result<u64> {
        ensure!(!self.failed(), "blob store disabled after a failed sync");
        // E110（main 依頼3）：追記は writer ロックで 1 本ずつ（番号順・位置順は従来どおり）。state の Mutex は索引の読み書きと
        // 位置の予約だけ短く握るので、HEAD（contains）と GET は 500KB の書き込みを待たない
        let _writer = self.writer.lock().unwrap();
        let existing = self.state.lock().unwrap().index.get(&id).copied();
        if let Some(entry) = existing {
            if self.read_entry(&id, entry)? != data {
                bail!("blob identifier already has different contents");
            }
            return Ok(entry.lsn);
        }
        // 旧形式の個別ファイルに同じ ID があれば、その内容を正とする。同じ本体なら追記せず成功（store_durable で同期済み）、
        // 違う本体は拒否して内容を変えない（混在の間の不変性。hdymac 検証 try/verify-blobstore の反証への修正）
        match std::fs::read(self.legacy.join(id.hyphenated().to_string())) {
            Ok(existing) if existing == data => return Ok(0),
            Ok(_) => bail!("blob identifier already has different contents"),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let mut record = Vec::with_capacity(HDR + data.len());
        record.extend_from_slice(&header(&id, data));
        record.extend_from_slice(data);
        // writer ロックの下では end を進める者がほかに無い（collect も同じロックを取る）ので、予約は読むだけでよい
        let off = self.state.lock().unwrap().end;
        // 失敗しても end は進めない。途中まで書いた分は次の追記が上書きし、停止した場合は起動時に切り詰める
        self.file.write_all_at(&record, off)?;
        if self.early_writeback {
            start_writeback(&self.file, off, record.len() as u64);
        }
        let lsn = {
            let mut state = self.state.lock().unwrap();
            state.end = off + record.len() as u64;
            state.lsn += 1;
            let lsn = state.lsn;
            state.index.insert(
                id,
                Entry {
                    off,
                    len: data.len() as u32,
                    lsn,
                },
            );
            lsn
        };
        self.written_bytes
            .fetch_add(record.len() as u64, Ordering::Relaxed);
        let (lock, ready) = &*self.written;
        let mut value = lock.lock().unwrap();
        if *value < lsn {
            *value = lsn;
        }
        ready.notify_one();
        Ok(lsn)
    }

    async fn wait_synced(&self, lsn: u64) -> anyhow::Result<()> {
        if lsn == 0 {
            return Ok(());
        }
        let mut synced = self.synced.subscribe();
        let state = *synced
            .wait_for(|state| state.lsn >= lsn || state.failed)
            .await
            .context("blob sync thread stopped")?;
        if state.lsn >= lsn {
            Ok(())
        } else {
            bail!("blob sync failed; body is not durable")
        }
    }

    /// 本体を耐久化してから返す。失敗（同期失敗を含む）なら Err で、呼び出し側は参照を commit しない。
    pub async fn put(self: &Arc<Self>, id: Uuid, data: Bytes) -> anyhow::Result<()> {
        let store = Arc::clone(self);
        let body = data.clone();
        let lsn = tokio::task::spawn_blocking(move || store.append(id, &body)).await??;
        self.wait_synced(lsn).await?;
        // 同期済みで、まだ索引に同じ記録がある本体だけを直近のメモリに入れる（Bytes の複製は参照の共有で、本体は複製しない）。
        // - lsn 0 は旧形式の個別ファイルに任せた本体（GC がそのファイルを消すのでメモリに持たない。pg18 の反証 1）
        // - 同期の後に初期化の GC（collect：writer→state→recent の順で空にする）が入っていれば、索引から消えているので入れない。
        //   索引の確認と投入を state のロックの下で行い、GC の clear と入れ違いにならないようにする（pg18 の反証 2）
        if lsn > 0 {
            let state = self.state.lock().unwrap();
            if state.index.get(&id).is_some_and(|entry| entry.lsn == lsn) {
                self.recent.lock().unwrap().insert(id, data);
            }
        }
        Ok(())
    }

    fn read_entry(&self, id: &Uuid, entry: Entry) -> anyhow::Result<Vec<u8>> {
        let mut buf = vec![0u8; HDR + entry.len as usize];
        self.file.read_exact_at(&mut buf, entry.off)?;
        let (stored_id, len, sum) = parse_header(&buf).context("blob header mismatch")?;
        ensure!(
            stored_id == *id && len == entry.len && checksum(&buf[HDR..]) == sum,
            "blob record mismatch"
        );
        buf.drain(..HDR);
        Ok(buf)
    }

    /// 試験用：直近の本体のメモリの容量を後から決める（env を触らない）
    #[cfg(test)]
    pub(super) fn set_recent_capacity_for_test(&self, cap: usize) {
        let mut recent = self.recent.lock().unwrap();
        recent.clear();
        recent.cap = cap;
    }

    /// 索引に有るか（本体は読まない）。E105 の HEAD（PUT の後・参照の commit 前の確認）用
    pub fn contains(&self, id: &Uuid) -> bool {
        self.state.lock().unwrap().index.contains_key(id)
    }

    /// 索引に無ければ None（旧形式の個別ファイルを読む）。ブロッキング。
    pub fn get(&self, id: &Uuid) -> anyhow::Result<Option<Vec<u8>>> {
        if let Some(body) = self.recent.lock().unwrap().get(id) {
            return Ok(Some(body.to_vec()));
        }
        let entry = self.state.lock().unwrap().index.get(id).copied();
        entry.map(|entry| self.read_entry(id, entry)).transpose()
    }

    /// 初期化後の GC。PG から参照されている（live の）記録が1つも無ければファイルを空にする。
    /// (参照されている記録の数, 空にしたか)。呼び出し側は排他の勧告ロックで進行中の PUT が無いことを保証する。ブロッキング。
    pub fn collect(&self, live: &HashSet<String>) -> anyhow::Result<(usize, bool)> {
        // E105 で PUT は勧告ロックの外に出たので、進行中の追記が終わるのを writer ロックで待ってから切り詰める
        // （追記の途中で set_len(0) すると、先頭に穴のある記録が索引に残り、再起動の走査で失われる）
        let _writer = self.writer.lock().unwrap();
        let mut state = self.state.lock().unwrap();
        let referenced = state
            .index
            .keys()
            .filter(|id| live.contains(&id.to_string()))
            .count();
        if referenced > 0 || state.end == 0 {
            return Ok((referenced, false));
        }
        ensure!(!self.failed(), "blob store disabled after a failed sync");
        self.file.set_len(0)?;
        self.file.sync_all()?;
        state.end = 0;
        state.index.clear();
        self.recent.lock().unwrap().clear();
        Ok((0, true))
    }

    pub fn status(&self) -> (usize, u64, u64, bool) {
        let state = self.state.lock().unwrap();
        (
            state.index.len(),
            state.end,
            self.syncs.load(Ordering::Relaxed),
            self.failed(),
        )
    }
}


#[cfg(test)]
mod recent_tests {
    use super::*;

    fn recent(cap: usize) -> Recent {
        Recent {
            cap,
            bytes: 0,
            map: HashMap::new(),
            order: std::collections::VecDeque::new(),
        }
    }

    // 容量 0 は無効、容量を超える本体は入れない、超えたら古い順に捨てる、同じ ID は二重に数えない、clear で空
    #[test]
    fn recent_keeps_newest_bodies_within_capacity() {
        let (a, b, c) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
        let mut off = recent(0);
        off.insert(a, Bytes::from_static(b"xx"));
        assert!(off.get(&a).is_none() && off.bytes == 0);

        let mut cache = recent(10);
        cache.insert(a, Bytes::from_static(b"aaaa"));
        cache.insert(a, Bytes::from_static(b"aaaa"));
        cache.insert(b, Bytes::from_static(b"bbbb"));
        assert_eq!(cache.bytes, 8);
        cache.insert(c, Bytes::from_static(b"cccc"));
        assert!(cache.get(&a).is_none(), "oldest is evicted first");
        assert_eq!(cache.get(&b).as_deref(), Some(&b"bbbb"[..]));
        assert_eq!(cache.get(&c).as_deref(), Some(&b"cccc"[..]));
        assert_eq!(cache.bytes, 8);
        cache.insert(Uuid::new_v4(), Bytes::from(vec![0u8; 11]));
        assert_eq!(cache.bytes, 8, "a body larger than the capacity is skipped");
        cache.clear();
        assert!(cache.get(&b).is_none() && cache.bytes == 0 && cache.order.is_empty());
    }

    // pg18 の反証 1・2：旧形式に任せた本体（lsn 0）はメモリに持たない。初期化の GC で空にした後は返さない
    #[tokio::test]
    async fn recent_does_not_serve_legacy_or_collected_bodies() {
        let directory = std::env::temp_dir().join(format!("isureal-recent-{}", Uuid::new_v4()));
        let store = AppendStore::open(&directory, 32 * 1024 * 1024).unwrap();
        store.set_recent_capacity_for_test(1024 * 1024);
        let legacy = Uuid::new_v4();
        super::super::store_durable(&directory, &legacy.hyphenated().to_string(), b"legacy-body")
            .unwrap();
        store
            .put(legacy, Bytes::from_static(b"legacy-body"))
            .await
            .unwrap();
        // 旧形式に任せた本体（lsn 0）は索引にもメモリにも無い。本体は個別ファイルにあり、サービス層が読む
        assert!(store.get(&legacy).unwrap().is_none());
        assert!(store.recent.lock().unwrap().get(&legacy).is_none());
        assert_eq!(
            std::fs::read(directory.join(legacy.hyphenated().to_string())).unwrap(),
            b"legacy-body"
        );
        std::fs::remove_file(directory.join(legacy.hyphenated().to_string())).unwrap();
        assert!(
            store.get(&legacy).unwrap().is_none(),
            "a legacy body must not outlive its file in memory"
        );
        let id = Uuid::new_v4();
        store
            .put(id, Bytes::from_static(b"appended-body"))
            .await
            .unwrap();
        assert!(store.recent.lock().unwrap().get(&id).is_some());
        assert_eq!(
            store.get(&id).unwrap().as_deref(),
            Some(&b"appended-body"[..])
        );
        let (_, truncated) = store.collect(&HashSet::new()).unwrap();
        assert!(truncated);
        assert!(
            store.get(&id).unwrap().is_none(),
            "a collected body must not come back from memory"
        );
        let _ = std::fs::remove_dir_all(&directory);
    }
}

/// 延長戦 D3：`ISUREAL_BLOB_NOSYNC=1` で、追記した本体の fdatasync を省く（ページキャッシュに書いた時点で確定扱い）。
/// asia2 では PG の WAL と同じディスクに書くので、同期の待ちが PG の待ちと重なっていた。ホストが落ちると直前の本体が失われうる
static NO_SYNC: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var("ISUREAL_BLOB_NOSYNC").as_deref() == Ok("1"));

#[cfg(test)]
mod tests;
