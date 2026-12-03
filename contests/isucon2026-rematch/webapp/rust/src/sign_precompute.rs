use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, LazyLock, RwLock};
use std::time::{Duration, Instant};

use futures_util::TryStreamExt;
use sha2::{Digest, Sha256};
use sqlx::postgres::PgConnectOptions;
use sqlx::{Connection, PgConnection};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::config::Config;
use crate::logger;

type ComputeSignature = fn(&[u8], &str, i64) -> [u8; 32];
const MAGIC: &[u8; 8] = b"ISUSIG02";
const LEGACY_MAGIC: &[u8; 8] = b"ISUSIG01";
const HEADER_SIZE: usize = 32;
const LEGACY_HEADER_SIZE: usize = 24;
const RECORD_SIZE: usize = 52;
const LEGACY_RECORD_SIZE: usize = 80;
const CHECKSUM_SIZE: usize = 32;
const MAX_RECORDS: usize = 2_200_000;
const MAX_KEYS: usize = 64_000;
const READ_BUFFER_SIZE: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
struct Record {
    image_id: [u8; 16],
    key_index: u32,
    signature: [u8; 32],
}

fn record_order(a: &Record, b: &Record) -> Ordering {
    a.image_id
        .cmp(&b.image_id)
        .then_with(|| a.key_index.cmp(&b.key_index))
}

#[derive(Debug, PartialEq, Eq)]
struct Table {
    exp: i64,
    keys: Vec<[u8; 32]>,
    records: Vec<Record>,
    legacy: bool,
    /// E574：引き当ての索引（keys と records から作る。ファイルには書かない）
    index: LookupIndex,
}

type FastHashMap<K, V> = std::collections::HashMap<K, V, foldhash::fast::RandomState>;

/// E574（E571 の asia1 の最終盤の perf：Table::lookup 1.43%、libc の memcmp 系 4.1%、SipHash 0.34%）：
/// 従来は鍵（最大 6.4 万件・32 バイト）とレコード（最大 220 万件・114MB）を 2 回の二分探索で引き、`[u8; N]` の比較が
/// 毎回 memcmp を呼び、220 万件の配列を約 21 回飛び回っていた。鍵は HashMap で 1 回、レコードは画像 ID の上位 18 bit の区画
/// （平均 約 8 件）の中だけを u128 の比較で探す。引き当ての結果は変わらない（同じ (画像 ID, 鍵) の組を引く）
#[derive(Debug, PartialEq, Eq, Default)]
struct LookupIndex {
    key_index: FastHashMap<[u8; 32], u32>,
    /// 画像 ID の上位 BUCKET_BITS ごとの records の開始位置（最後は records.len()）
    buckets: Vec<u32>,
}

const BUCKET_BITS: u32 = 18;

fn bucket_of(image_id: u128) -> usize {
    (image_id >> (128 - BUCKET_BITS)) as usize
}

impl LookupIndex {
    /// records は record_order で並んでいること（build と read_table が確かめた後に呼ぶ）
    fn new(keys: &[[u8; 32]], records: &[Record]) -> Self {
        let mut key_index = FastHashMap::default();
        key_index.reserve(keys.len());
        for (index, key) in keys.iter().enumerate() {
            key_index.insert(*key, u32::try_from(index).expect("MAX_KEYS fits a u32"));
        }
        let mut buckets = vec![0u32; (1 << BUCKET_BITS) + 1];
        for record in records {
            buckets[bucket_of(u128::from_be_bytes(record.image_id)) + 1] += 1;
        }
        for i in 1..buckets.len() {
            buckets[i] += buckets[i - 1];
        }
        Self { key_index, buckets }
    }
}

#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
struct Source {
    image_id: u128,
    key: [u8; 32],
}

fn canonical_uuid(image_id: &str) -> Option<u128> {
    let uuid = Uuid::parse_str(image_id).ok()?;
    let mut buffer = [0; 36];
    (uuid.hyphenated().encode_lower(&mut buffer) == image_id).then(|| uuid.as_u128())
}

impl Table {
    #[cfg(test)]
    fn build(exp: i64, sources: &[Source], compute: ComputeSignature) -> Self {
        Self::build_with_previous(exp, sources, compute, None).unwrap()
    }

    fn build_with_previous(
        exp: i64,
        sources: &[Source],
        compute: ComputeSignature,
        previous: Option<&Table>,
    ) -> io::Result<Self> {
        if sources.len() > MAX_RECORDS {
            return Err(invalid_data());
        }
        let mut key_set = BTreeSet::new();
        for source in sources {
            key_set.insert(<[u8; 32]>::from(Sha256::digest(source.key)));
            if key_set.len() > MAX_KEYS {
                return Err(invalid_data());
            }
        }
        let keys: Vec<[u8; 32]> = key_set.into_iter().collect();
        let mut records = Vec::with_capacity(sources.len());
        for source in sources {
            let image_id = Uuid::from_u128(source.image_id).to_string();
            records.push(Record {
                image_id: source.image_id.to_be_bytes(),
                key_index: u32::try_from(
                    keys.binary_search(&Sha256::digest(source.key).into())
                        .unwrap(),
                )
                .expect("source limit fits a u32 key index"),
                signature: previous
                    .filter(|table| table.exp == exp)
                    .and_then(|table| table.lookup(&source.key, &image_id))
                    .unwrap_or_else(|| compute(&source.key, &image_id, exp)),
            });
        }
        records.sort_unstable_by(record_order);
        records.dedup_by(|a, b| record_order(a, b) == Ordering::Equal);
        let index = LookupIndex::new(&keys, &records);
        Ok(Self {
            exp,
            keys,
            records,
            legacy: false,
            index,
        })
    }

    fn lookup(&self, key: &[u8], image_id: &str) -> Option<[u8; 32]> {
        let image_id = canonical_uuid(image_id)?;
        let key_index = *self.index.key_index.get(&key_hash(key))?;
        let bucket = bucket_of(image_id);
        let start = *self.index.buckets.get(bucket)? as usize;
        let end = *self.index.buckets.get(bucket + 1)? as usize;
        let records = self.records.get(start..end)?;
        let index = records
            .binary_search_by(|record| {
                u128::from_be_bytes(record.image_id)
                    .cmp(&image_id)
                    .then_with(|| record.key_index.cmp(&key_index))
            })
            .ok()?;
        Some(records[index].signature)
    }
}

static TABLES: LazyLock<RwLock<Vec<Arc<Table>>>> = LazyLock::new(|| RwLock::new(Vec::new()));
static STARTED: AtomicBool = AtomicBool::new(false);

/// E293：表の引き当てに使う鍵のハッシュ。鍵は利用者ごとの 32 バイトで、Memories の 1 応答で何十〜何百の URL を同じ鍵で
/// 署名するのに、URL ごとに SHA-256 を計算していた（asia2 の app の perf で sha256_compress 16〜20%）。
/// 鍵→ハッシュを 16 分割の小さな表に覚える（鍵の種類は利用者数、数千）。32 バイトでない鍵はそのまま計算する
/// E574：ハッシュ関数は SipHash から foldhash へ（perf の SipHash 0.34%）
type KeyHashShard = RwLock<FastHashMap<[u8; 32], [u8; 32]>>;
static KEY_HASHES: LazyLock<Vec<KeyHashShard>> =
    LazyLock::new(|| (0..16).map(|_| RwLock::new(FastHashMap::default())).collect());

fn key_hash(key: &[u8]) -> [u8; 32] {
    let Ok(key) = <[u8; 32]>::try_from(key) else {
        return Sha256::digest(key).into();
    };
    let shard = &KEY_HASHES[usize::from(key[0] & 0x0f)];
    if let Some(hash) = shard.read().unwrap().get(&key) {
        return *hash;
    }
    let hash: [u8; 32] = Sha256::digest(key).into();
    shard.write().unwrap().insert(key, hash);
    hash
}

pub(crate) fn lookup(key: &[u8], image_id: &str, exp: i64) -> Option<[u8; 32]> {
    TABLES
        .read()
        .unwrap()
        .iter()
        .find(|table| table.exp == exp)?
        .lookup(key, image_id)
}

fn invalid_data() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid signature cache table")
}

fn table_path(directory: &Path, exp: i64) -> PathBuf {
    // The push service uses rsync --ignore-existing. A new name lets the
    // immutable V2 table reach readers which already have the V1 table.
    directory.join(format!("{exp}.v2.bin"))
}

fn open_table(directory: &Path, exp: i64) -> io::Result<File> {
    match File::open(table_path(directory, exp)) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            File::open(directory.join(format!("{exp}.bin")))
        }
        result => result,
    }
}

fn write_table(directory: &Path, table: &Table) -> io::Result<()> {
    if table.records.len() > MAX_RECORDS
        || table.keys.len() > MAX_KEYS
        || table.keys.windows(2).any(|pair| pair[0] >= pair[1])
        || table
            .records
            .iter()
            .any(|record| record.key_index as usize >= table.keys.len())
        || table
            .records
            .windows(2)
            .any(|pair| record_order(&pair[0], &pair[1]) != Ordering::Less)
    {
        return Err(invalid_data());
    }
    fs::create_dir_all(directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
    }
    let temporary = directory.join(format!(".{exp}-{}.tmp", Uuid::new_v4(), exp = table.exp));
    let result = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut writer = BufWriter::new(options.open(&temporary)?);
        let mut checksum = Sha256::new();
        let mut header = [0; HEADER_SIZE];
        header[..8].copy_from_slice(MAGIC);
        header[8..16].copy_from_slice(&table.exp.to_be_bytes());
        let count = u64::try_from(table.records.len()).map_err(|_| invalid_data())?;
        header[16..24].copy_from_slice(&count.to_be_bytes());
        header[24..32].copy_from_slice(
            &u64::try_from(table.keys.len())
                .map_err(|_| invalid_data())?
                .to_be_bytes(),
        );
        writer.write_all(&header)?;
        checksum.update(header);
        for key in &table.keys {
            writer.write_all(key)?;
            checksum.update(key);
        }
        for record in &table.records {
            let mut bytes = [0; RECORD_SIZE];
            bytes[..16].copy_from_slice(&record.image_id);
            bytes[16..20].copy_from_slice(&record.key_index.to_be_bytes());
            bytes[20..52].copy_from_slice(&record.signature);
            writer.write_all(&bytes)?;
            checksum.update(bytes);
        }
        writer.write_all(&checksum.finalize())?;
        writer.flush()?;
        writer.get_ref().sync_all()?;
        drop(writer);
        fs::rename(&temporary, table_path(directory, table.exp))?;
        File::open(directory)?.sync_all()
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

fn read_table(directory: &Path, exp: i64) -> io::Result<Table> {
    let file = open_table(directory, exp)?;
    let file_size = file.metadata()?.len();
    let mut reader = BufReader::with_capacity(READ_BUFFER_SIZE, file);
    let mut checksum = Sha256::new();
    let header = read_hashed::<LEGACY_HEADER_SIZE>(&mut reader, &mut checksum)?;
    let legacy = &header[..8] == LEGACY_MAGIC;
    if !legacy && &header[..8] != MAGIC {
        return Err(invalid_data());
    }
    let stored_exp = i64::from_be_bytes(header[8..16].try_into().unwrap());
    let count = usize::try_from(u64::from_be_bytes(header[16..24].try_into().unwrap()))
        .map_err(|_| invalid_data())?;
    if stored_exp != exp || count > MAX_RECORDS {
        return Err(invalid_data());
    }
    let key_count = if legacy {
        0
    } else {
        usize::try_from(u64::from_be_bytes(read_hashed::<8>(
            &mut reader,
            &mut checksum,
        )?))
        .map_err(|_| invalid_data())?
    };
    if key_count > MAX_KEYS {
        return Err(invalid_data());
    }
    let header_size = if legacy {
        LEGACY_HEADER_SIZE
    } else {
        HEADER_SIZE
    };
    let record_size = if legacy {
        LEGACY_RECORD_SIZE
    } else {
        RECORD_SIZE
    };
    let expected = count
        .checked_mul(record_size)
        .and_then(|size| size.checked_add(header_size + key_count * 32 + CHECKSUM_SIZE))
        .ok_or_else(invalid_data)?;
    if file_size != u64::try_from(expected).map_err(|_| invalid_data())? {
        return Err(invalid_data());
    }
    let mut keys = Vec::with_capacity(key_count);
    for _ in 0..key_count {
        let key = read_hashed::<32>(&mut reader, &mut checksum)?;
        if keys.last().is_some_and(|previous| previous >= &key) {
            return Err(invalid_data());
        }
        keys.push(key);
    }
    let mut records = Vec::with_capacity(count);
    if legacy {
        let mut dictionary = BTreeMap::new();
        let mut previous = None;
        for _ in 0..count {
            let bytes = read_hashed::<LEGACY_RECORD_SIZE>(&mut reader, &mut checksum)?;
            let image_id: [u8; 16] = bytes[..16].try_into().unwrap();
            let key: [u8; 32] = bytes[16..48].try_into().unwrap();
            let order = (image_id, key);
            if previous.is_some_and(|previous| previous >= order) {
                return Err(invalid_data());
            }
            previous = Some(order);
            let next_index = u32::try_from(dictionary.len()).map_err(|_| invalid_data())?;
            let key_index = *dictionary.entry(key).or_insert(next_index);
            if dictionary.len() > MAX_KEYS {
                return Err(invalid_data());
            }
            records.push(Record {
                image_id,
                key_index,
                signature: bytes[48..80].try_into().unwrap(),
            });
        }
        let mut remap = vec![0; dictionary.len()];
        for (index, (key, old_index)) in dictionary.into_iter().enumerate() {
            remap[old_index as usize] = u32::try_from(index).map_err(|_| invalid_data())?;
            keys.push(key);
        }
        for record in &mut records {
            record.key_index = remap[record.key_index as usize];
        }
    } else {
        for _ in 0..count {
            let bytes = read_hashed::<RECORD_SIZE>(&mut reader, &mut checksum)?;
            let record = Record {
                image_id: bytes[..16].try_into().unwrap(),
                key_index: u32::from_be_bytes(bytes[16..20].try_into().unwrap()),
                signature: bytes[20..52].try_into().unwrap(),
            };
            if record.key_index as usize >= key_count {
                return Err(invalid_data());
            }
            records.push(record);
        }
    }
    if records
        .windows(2)
        .any(|pair| record_order(&pair[0], &pair[1]) != Ordering::Less)
    {
        return Err(invalid_data());
    }
    let mut stored_checksum = [0; CHECKSUM_SIZE];
    reader.read_exact(&mut stored_checksum)?;
    if !bool::from(checksum.finalize()[..].ct_eq(&stored_checksum)) || reader.read(&mut [0])? != 0 {
        return Err(invalid_data());
    }
    let index = LookupIndex::new(&keys, &records);
    Ok(Table {
        exp,
        keys,
        records,
        legacy,
        index,
    })
}

fn read_hashed<const N: usize>(
    reader: &mut impl Read,
    checksum: &mut Sha256,
) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    reader.read_exact(&mut bytes)?;
    checksum.update(bytes);
    Ok(bytes)
}

fn is_current_format(directory: &Path, exp: i64) -> io::Result<bool> {
    let mut magic = [0; 8];
    open_table(directory, exp)?.read_exact(&mut magic)?;
    Ok(&magic == MAGIC)
}

fn refresh_current(
    tables: &RwLock<Vec<Arc<Table>>>,
    directory: &Path,
    current: i64,
    step: i64,
) -> io::Result<()> {
    {
        let mut tables = tables.write().unwrap();
        tables.retain(|table| table.exp == current);
        if let Some(table) = tables.first() {
            if !table.legacy || !is_current_format(directory, current)? {
                return Ok(());
            }
            // Drop the old table before allocating its replacement. Requests use
            // the ordinary HMAC path until the complete new table is verified.
            tables.clear();
        }
    }
    let table = read_table(directory, current)?;
    tables.write().unwrap().push(Arc::new(table));
    // deploy unit waits for this invocation's validated current table. Emit
    // before the producer starts the next table, which may take minutes.
    logger::warn(&format!(
        "signature cache loaded current={current} step={step}"
    ));
    Ok(())
}

async fn fetch_sources(connection: &mut PgConnection) -> anyhow::Result<Vec<Source>> {
    let mut rows = sqlx::query_as::<_, (String, String)>(
        r#"
  SELECT p.image_id, u.secret_key_hash FROM posts p JOIN users u ON u.id = p.author_id
  UNION ALL
  SELECT u.profile_image_id, u.secret_key_hash FROM users u WHERE u.profile_image_id IS NOT NULL
  UNION ALL
  SELECT r.image_id, u.secret_key_hash FROM realmojis r JOIN users u ON u.id = r.reactor_id
  LIMIT $1
 "#,
    )
    .bind(i64::try_from(MAX_RECORDS + 1)?)
    .fetch(connection);
    let mut sources = Vec::new();
    let mut row_count = 0;
    while let Some((image_id, secret_key_hash)) = rows.try_next().await? {
        row_count += 1;
        if row_count > MAX_RECORDS {
            return Err(anyhow::anyhow!("signature cache source limit exceeded"));
        }
        let Some(image_id) = canonical_uuid(&image_id) else {
            continue;
        };
        let Some(key) = hex::decode(secret_key_hash)
            .ok()
            .and_then(|key| key.try_into().ok())
        else {
            continue;
        };
        sources.push(Source { image_id, key });
    }
    sources.sort_unstable();
    sources.dedup();
    Ok(sources)
}

async fn connect_sources(dsn: &str) -> anyhow::Result<Vec<Source>> {
    let options = PgConnectOptions::from_str(dsn)?.application_name("isureal-sign-precompute");
    let mut connection = PgConnection::connect_with(&options).await?;
    let sources = fetch_sources(&mut connection).await;
    connection.close().await?;
    sources
}

#[cfg(target_os = "linux")]
fn lower_priority() {
    unsafe extern "C" {
        fn setpriority(
            which: std::ffi::c_int,
            who: u32,
            priority: std::ffi::c_int,
        ) -> std::ffi::c_int;
    }
    // SAFETY: PRIO_PROCESS=0, who=0 selects the calling Linux thread; no pointers
    // cross the FFI boundary. Linux niceness is per-thread, unlike other Unix OSes.
    if unsafe { setpriority(0, 0, 19) } != 0 {
        logger::error(
            "failed to lower signature worker priority",
            &io::Error::last_os_error(),
        );
    }
}

#[cfg(not(target_os = "linux"))]
fn lower_priority() {}

fn poll_delay(timestamp: i64, current: i64, expire_at: fn(i64) -> i64) -> Duration {
    // Keep only the current table, but wake at the bucket boundary instead of
    // spending up to 30 seconds computing new-exp signatures on demand.
    let seconds = (0..=30)
        .find(|seconds| expire_at(timestamp + seconds) != current)
        .unwrap_or(30);
    Duration::from_secs(u64::try_from(seconds).expect("poll delay is between 0 and 30"))
}

pub(crate) fn start(
    config: &Config,
    compute: ComputeSignature,
    expire_at: fn(i64) -> i64,
    step: i64,
) {
    if STARTED.swap(true, AtomicOrdering::AcqRel) {
        return;
    }
    let producer = std::env::var("ISUREAL_SIGN_PRECOMPUTE").is_ok_and(|value| value == "1");
    let directory = std::env::var_os("ISUREAL_SIGN_CACHE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("../sigcache"));
    let dsn = config.database_dsn();
    let result = std::thread::Builder::new()
        .name("signature-cache".to_owned())
        .spawn(move || {
            lower_priority();
            let runtime = if producer {
                match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => Some(runtime),
                    Err(err) => {
                        logger::error("failed to start signature worker runtime", &err);
                        return;
                    }
                }
            } else {
                None
            };
            let mut ready = BTreeSet::new();
            loop {
                let current = expire_at(chrono::Utc::now().timestamp());
                if let Err(err) = refresh_current(&TABLES, &directory, current, step)
                    && err.kind() != io::ErrorKind::NotFound
                {
                    logger::error("failed to read signature cache", &err);
                }
                ready.retain(|exp| *exp == current || *exp == current + step);
                let mut sources = None;
                for exp in [current, current + step] {
                    let Some(runtime) = &runtime else {
                        continue;
                    };
                    if ready.contains(&exp) {
                        continue;
                    }
                    let previous = match read_table(&directory, exp) {
                        Ok(table) if !table.legacy => {
                            ready.insert(exp);
                            continue;
                        }
                        Ok(table) => Some(table),
                        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
                        Err(err) => {
                            logger::error("failed to read signature cache", &err);
                            None
                        }
                    };
                    if sources.is_none() {
                        match runtime.block_on(connect_sources(&dsn)) {
                            Ok(value) => sources = Some(value),
                            Err(err) => {
                                logger::error("failed to load signature cache sources", &err);
                                break;
                            }
                        }
                    }
                    let started = Instant::now();
                    let table = match Table::build_with_previous(
                        exp,
                        sources.as_ref().unwrap(),
                        compute,
                        previous.as_ref(),
                    ) {
                        Ok(table) => table,
                        Err(err) => {
                            logger::error("failed to build signature cache", &err);
                            continue;
                        }
                    };
                    drop(previous);
                    if let Err(err) = write_table(&directory, &table) {
                        logger::error("failed to publish signature cache", &err);
                        continue;
                    }
                    logger::warn(&format!(
                        "signature cache ready exp={exp} records={} elapsed_ms={}",
                        table.records.len(),
                        started.elapsed().as_millis()
                    ));
                    ready.insert(exp);
                    drop(table);
                    if exp == current
                        && let Err(err) = refresh_current(&TABLES, &directory, current, step)
                    {
                        logger::error("failed to load published signature cache", &err);
                    }
                }
                if producer && let Ok(files) = fs::read_dir(&directory) {
                    for file in files.flatten() {
                        let name = file.file_name();
                        let Some(exp) = name
                            .to_str()
                            .and_then(|name| {
                                name.strip_suffix(".v2.bin")
                                    .or_else(|| name.strip_suffix(".bin"))
                            })
                            .and_then(|exp| exp.parse::<i64>().ok())
                        else {
                            continue;
                        };
                        if exp < current {
                            let _ = fs::remove_file(file.path());
                        }
                    }
                }
                std::thread::sleep(poll_delay(
                    chrono::Utc::now().timestamp(),
                    current,
                    expire_at,
                ));
            }
        });
    if let Err(err) = result {
        STARTED.store(false, AtomicOrdering::Release);
        logger::error("failed to start signature cache thread", &err);
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod bucket_width_tests;
