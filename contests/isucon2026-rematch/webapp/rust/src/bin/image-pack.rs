//! X7：初期データの画像本体を1ファイル（images.pack）と索引（images.pack.idx）にまとめる CLI（implementer-02）。
//! DB 行・耐久 blob・PG のファイルは読むだけで変更しない。走行と重ねない（asia2 の PG を 13GB 読み、asia1 のディスクに書く）。
//!
//!   image-pack build  [--pack PATH] [--batch N] [--max-bytes N] [--min-free-bytes N] [--prune] [--cache-dir DIR]
//!       image_directory の初期データ（created_at <= initial_data_boundary、blob_external=false）を (id, created_at) 順に読み、
//!       PATH.partial に連結して PATH.journal に位置を記録する。途中で止めても再実行で続きから（journal と partial の長さを照合）。
//!       --max-bytes で1回の書き込み量を区切り（走行の合間に分けて作れる、exit 2）、--min-free-bytes を割る前に止まる（exit 2）。
//!       --prune は書き終えた分の imgcache の個別ファイルをその場で消す（ディスクの空きを確保。消した ID は完成まで DB 読みに戻る）。
//!       全件を書き終えると索引を書き（tmp→rename）、PATH.partial を PATH に rename し、journal を消す。
//!   image-pack verify [--pack PATH] [--sample N]
//!       索引から N 件を等間隔に取り、pack の本体と DB の本体を比べる。
//!   image-pack prune  [--pack PATH] [--cache-dir DIR] [--dry-run]
//!       索引に有る ID の imgcache の個別ファイルを消す（アプリが pack を読むようになってから。cache-cleanup と同じ flock）。
//!   image-pack status [--pack PATH]
//!
//! 接続は ISUREAL_DB_*（資格情報は表示しない）。アプリが pack を読むのは ISUREAL_IMAGE_PACK=PATH を付けて再起動してから。
use std::collections::HashSet;
use std::ffi::CString;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use chrono::{DateTime, SecondsFormat, Utc};
use isureal::image_cache::CLEANUP_LOCK_ID;
use isureal::image_pack::{Index, canonical_uuid, index_path, load_index};
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Row};
use uuid::Uuid;

struct Options {
    command: String,
    pack: PathBuf,
    cache_dir: PathBuf,
    batch: i64,
    max_bytes: u64,
    min_free: u64,
    prune: bool,
    dry_run: bool,
    sample: usize,
    /// 本体を並べる順。`id`（既定、ID 順）か `owner`（所有者・作成順。I7b：export が 1 人分を連続して読める）
    order: String,
}

fn options() -> anyhow::Result<Options> {
    let mut arguments = std::env::args().skip(1);
    let command = arguments.next().unwrap_or_else(|| "status".to_owned());
    if command == "--help" || command == "-h" {
        println!(
            "image-pack build|verify|prune|status [--pack PATH] [--cache-dir DIR] [--batch N] [--max-bytes N] [--min-free-bytes N] [--prune] [--dry-run] [--sample N]"
        );
        std::process::exit(0);
    }
    let mut options = Options {
        command,
        pack: PathBuf::from("/home/isucon/webapp/images.pack"),
        cache_dir: PathBuf::from("/home/isucon/webapp/imgcache"),
        batch: 1000,
        max_bytes: 0,
        // 走行中のアップロード（blobs.dat 約1〜3GB）と app の imgcache 下限 4GiB の分を残す
        min_free: 6 * 1024 * 1024 * 1024,
        prune: false,
        dry_run: false,
        sample: 200,
        order: "id".to_owned(),
    };
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--pack" => options.pack = arguments.next().context("missing pack path")?.into(),
            "--cache-dir" => {
                options.cache_dir = arguments.next().context("missing cache directory")?.into()
            }
            "--batch" => options.batch = arguments.next().context("missing batch")?.parse()?,
            "--max-bytes" => {
                options.max_bytes = arguments.next().context("missing byte limit")?.parse()?
            }
            "--min-free-bytes" => {
                options.min_free = arguments.next().context("missing free space")?.parse()?
            }
            "--sample" => options.sample = arguments.next().context("missing sample")?.parse()?,
            "--prune" => options.prune = true,
            "--dry-run" => options.dry_run = true,
            "--order" => options.order = arguments.next().context("missing order")?,
            "--help" => {
                println!(
                    "image-pack build|verify|prune|status [--pack PATH] [--cache-dir DIR] [--batch N] [--max-bytes N] [--min-free-bytes N] [--prune] [--dry-run] [--sample N] [--order id|owner]"
                );
                std::process::exit(0);
            }
            _ => bail!("unknown option: {argument}"),
        }
    }
    ensure!(
        matches!(options.order.as_str(), "id" | "owner"),
        "order must be id or owner"
    );
    ensure!(
        (1..=5000).contains(&options.batch),
        "batch must be 1..=5000"
    );
    ensure!(
        options.pack.is_absolute() && options.pack.parent().is_some(),
        "pack path must be absolute"
    );
    Ok(options)
}

fn partial_path(pack: &Path) -> PathBuf {
    let mut name = pack.as_os_str().to_owned();
    name.push(".partial");
    PathBuf::from(name)
}

fn journal_path(pack: &Path) -> PathBuf {
    let mut name = pack.as_os_str().to_owned();
    name.push(".journal");
    PathBuf::from(name)
}

#[allow(clippy::unnecessary_cast)] // statvfs の整数幅は Linux と Darwin で異なる
fn free_bytes(directory: &Path) -> anyhow::Result<u64> {
    use std::os::unix::ffi::OsStrExt;
    let path = CString::new(directory.as_os_str().as_bytes())?;
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: path は NUL 終端、stats は書き込み可能な領域
    if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: 成功時に statvfs が初期化している
    let stats = unsafe { stats.assume_init() };
    Ok((stats.f_bavail as u64).saturating_mul(stats.f_frsize as u64))
}

struct JournalEntry {
    id: String,
    created_at: DateTime<Utc>,
    offset: u64,
    len: u32,
}

fn read_journal(path: &Path) -> anyhow::Result<Vec<JournalEntry>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut entries = Vec::new();
    for (number, line) in BufReader::new(file).lines().enumerate() {
        let line = line?;
        let mut fields = line.split('\t');
        let (Some(id), Some(created_at), Some(offset), Some(len)) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            bail!("journal line {} is malformed", number + 1);
        };
        entries.push(JournalEntry {
            id: id.to_owned(),
            created_at: DateTime::parse_from_rfc3339(created_at)?.with_timezone(&Utc),
            offset: offset.parse()?,
            len: len.parse()?,
        });
    }
    Ok(entries)
}

async fn connect() -> anyhow::Result<PgPool> {
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&isureal::config_from_env().database_dsn())
        .await
        .map_err(|_| anyhow::anyhow!("database connection failed; nothing written"))?;
    sqlx::query("SET statement_timeout = '120s'")
        .execute(&pool)
        .await?;
    Ok(pool)
}

/// cache-cleanup・cache-warm と同じ root の制約と排他
fn open_cache(path: &Path) -> anyhow::Result<File> {
    ensure!(
        !fs::symlink_metadata(path)?.file_type().is_symlink(),
        "cache root must not be a symlink"
    );
    let directory = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    ensure!(
        path.file_name().is_some_and(|name| name == "imgcache")
            && path
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == "webapp"),
        "refusing a cache root outside PATH/webapp/imgcache"
    );
    // SAFETY: 開いた directory の fd。flock はポインタを参照しない
    ensure!(
        unsafe { libc::flock(directory.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
        "another cache-cleanup/cache-warm/image-pack owns the cache directory"
    );
    Ok(directory)
}

fn unlink_cached(directory: &File, id: &str) -> std::io::Result<bool> {
    let name = CString::new(id).map_err(|_| std::io::Error::other("NUL in file name"))?;
    // SAFETY: 保持している dirfd に対する相対の unlink
    if unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) } == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    if err.kind() == std::io::ErrorKind::NotFound {
        Ok(false)
    } else {
        Err(err)
    }
}

async fn build(options: &Options) -> anyhow::Result<i32> {
    let pack = &options.pack;
    let (partial, journal, idx) = (partial_path(pack), journal_path(pack), index_path(pack));
    if pack.exists() && idx.exists() {
        println!(
            "{}",
            serde_json::json!({"status":"already_built","pack":pack,"index":idx})
        );
        return Ok(0);
    }
    ensure!(
        !pack.exists(),
        "{} exists without an index; move it away before building",
        pack.display()
    );
    let directory = pack.parent().unwrap().to_path_buf();
    let cache = options
        .prune
        .then(|| open_cache(&options.cache_dir))
        .transpose()?;

    // 再開：journal の記録と partial の長さを照合する
    let mut entries = read_journal(&journal)?;
    let expected = entries.last().map_or(0, |e| e.offset + u64::from(e.len));
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .read(true)
        .open(&partial)?;
    let actual = file.metadata()?.len();
    ensure!(
        actual >= expected,
        "{} is shorter ({actual}) than the journal ({expected}); remove both and rebuild",
        partial.display()
    );
    if actual > expected {
        // 書きかけの末尾（journal に無い分）を切り詰める
        file.set_len(expected)?;
    }
    let pool = connect().await?;
    let owner_order = options.order == "owner";
    // keyset の位置：ID 順は (id, created_at)、所有者順は (owner_user_id, created_at, id)。再開は journal の最後の行から
    // （所有者順ではその画像の所有者を引き直す）
    let mut cursor: (String, DateTime<Utc>, String) = match entries.last() {
        None => (String::new(), DateTime::UNIX_EPOCH, String::new()),
        Some(e) if owner_order => {
            let owner: String = sqlx::query_scalar(
                "SELECT owner_user_id FROM image_directory WHERE id = $1 AND created_at = $2",
            )
            .bind(&e.id)
            .bind(e.created_at)
            .fetch_one(&pool)
            .await
            .context("owner of the last journal entry")?;
            (owner, e.created_at, e.id.clone())
        }
        Some(e) => (e.id.clone(), e.created_at, String::new()),
    };
    let mut offset = expected;
    let mut writer = BufWriter::with_capacity(4 * 1024 * 1024, file);
    let mut journal_writer = BufWriter::new(
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&journal)?,
    );
    let (mut scanned, mut written, mut written_bytes, mut pruned) = (0_u64, 0_u64, 0_u64, 0_u64);
    let resumed = entries.len();
    let mut stop = None;
    'batches: loop {
        let mut tx = pool.begin().await?;
        // 初期化（reset）中は止める。Cleanup・warm と同じ共有のフェンス
        let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock_shared($1)")
            .bind(CLEANUP_LOCK_ID)
            .fetch_one(&mut *tx)
            .await?;
        if !locked {
            stop = Some("initialize_active");
            break;
        }
        // (id, created_at, owner_user_id) を並べる順に
        let keys: Vec<(String, DateTime<Utc>, String)> = if owner_order {
            sqlx::query_as(
                "SELECT id, created_at, owner_user_id FROM image_directory \
                 WHERE (owner_user_id, created_at, id) > ($1, $2, $3) \
                   AND created_at <= (SELECT created_at FROM initial_data_boundary) \
                 ORDER BY owner_user_id, created_at, id LIMIT $4",
            )
            .bind(&cursor.0)
            .bind(cursor.1)
            .bind(&cursor.2)
            .bind(options.batch)
            .fetch_all(&mut *tx)
            .await?
        } else {
            sqlx::query_as(
                "SELECT id, created_at, owner_user_id FROM image_directory \
                 WHERE (id, created_at) > ($1, $2) \
                   AND created_at <= (SELECT created_at FROM initial_data_boundary) \
                 ORDER BY id, created_at LIMIT $3",
            )
            .bind(&cursor.0)
            .bind(cursor.1)
            .bind(options.batch)
            .fetch_all(&mut *tx)
            .await?
        };
        let Some(last) = keys.last() else {
            tx.commit().await?;
            break;
        };
        cursor = if owner_order {
            (last.2.clone(), last.1, last.0.clone())
        } else {
            (last.0.clone(), last.1, String::new())
        };
        scanned += keys.len() as u64;
        let (mut ids, mut created) = (Vec::new(), Vec::new());
        for (id, created_at, _) in &keys {
            if canonical_uuid(id).is_some() {
                ids.push(id.clone());
                created.push(*created_at);
            }
        }
        if ids.is_empty() {
            tx.commit().await?;
            continue;
        }
        let fetched = sqlx::query(
            "SELECT i.id, i.created_at, i.data FROM image_objects i \
             JOIN unnest($1::varchar[], $2::timestamptz[]) AS k(id, created_at) \
               ON i.id = k.id AND i.created_at = k.created_at \
             WHERE i.blob_external = false",
        )
        .bind(&ids)
        .bind(&created)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        // 本体は keys の順（並べる順）に書く。本体の無い ID（blob_external）は飛ばす
        let mut bodies: std::collections::HashMap<(String, DateTime<Utc>), sqlx::postgres::PgRow> =
            std::collections::HashMap::with_capacity(fetched.len());
        for row in fetched {
            let id: String = row.try_get(0)?;
            let created_at: DateTime<Utc> = row.try_get(1)?;
            bodies.insert((id, created_at), row);
        }
        let rows: Vec<sqlx::postgres::PgRow> = ids
            .iter()
            .zip(&created)
            .filter_map(|(id, created_at)| bodies.remove(&(id.clone(), *created_at)))
            .collect();
        // 空きはバッチごとに1回見る（このバッチ全部を書いても下限を割らないこと）
        let batch_bytes: u64 = rows
            .iter()
            .map(|row| {
                row.try_get::<Vec<u8>, _>(2)
                    .map_or(0, |data| data.len() as u64)
            })
            .sum();
        if free_bytes(&directory)?.saturating_sub(batch_bytes) < options.min_free {
            stop = Some("min_free");
            break;
        }
        let mut batch_entries = Vec::with_capacity(rows.len());
        for row in rows {
            let id: String = row.try_get(0)?;
            let created_at: DateTime<Utc> = row.try_get(1)?;
            let data: Vec<u8> = row.try_get(2)?;
            let len = u32::try_from(data.len()).context("image larger than 4GiB")?;
            if options.max_bytes > 0 && written_bytes + data.len() as u64 > options.max_bytes {
                stop = Some("max_bytes");
                break;
            }
            writer.write_all(&data)?;
            batch_entries.push(JournalEntry {
                id,
                created_at,
                offset,
                len,
            });
            offset += u64::from(len);
            written += 1;
            written_bytes += u64::from(len);
        }
        // 本体をディスクに落としてから journal に記録する（journal は書けた分しか指さない）
        writer.flush()?;
        writer.get_ref().sync_data()?;
        for entry in &batch_entries {
            writeln!(
                journal_writer,
                "{}\t{}\t{}\t{}",
                entry.id,
                entry
                    .created_at
                    .to_rfc3339_opts(SecondsFormat::Micros, true),
                entry.offset,
                entry.len
            )?;
        }
        journal_writer.flush()?;
        journal_writer.get_ref().sync_data()?;
        if let Some(cache) = &cache {
            for entry in &batch_entries {
                if unlink_cached(cache, &entry.id)? {
                    pruned += 1;
                }
            }
        }
        entries.extend(batch_entries);
        if stop.is_some() {
            break 'batches;
        }
    }
    pool.close().await;
    let mut summary = serde_json::json!({
        "status": stop.unwrap_or("complete"),
        "resumed_entries": resumed,
        "scanned": scanned,
        "written": written,
        "written_bytes": written_bytes,
        "pruned_cache_files": pruned,
        "total_entries": entries.len(),
        "pack_bytes": offset,
        "free_bytes": free_bytes(&directory)?,
    });
    if stop.is_some() {
        println!("{summary}");
        return Ok(2);
    }
    // 完成：索引（tmp→rename）、partial→pack、journal を消す
    let index = Index::build(
        entries
            .iter()
            .filter_map(|e| Some((canonical_uuid(&e.id)?, e.offset, e.len)))
            .collect(),
        offset,
    )?;
    let idx_tmp = {
        let mut name = idx.as_os_str().to_owned();
        name.push(".tmp");
        PathBuf::from(name)
    };
    {
        let mut out = File::create(&idx_tmp)?;
        out.write_all(&index.encode())?;
        out.sync_all()?;
    }
    drop(writer);
    fs::rename(&partial, pack)?;
    fs::rename(&idx_tmp, &idx)?;
    File::open(&directory)?.sync_all()?;
    fs::remove_file(&journal)?;
    summary["index_entries"] = serde_json::json!(index.len());
    summary["pack"] = serde_json::json!(pack);
    summary["index"] = serde_json::json!(idx);
    println!("{summary}");
    Ok(0)
}

async fn verify(options: &Options) -> anyhow::Result<i32> {
    let index = load_index(&options.pack)?;
    let pack = File::open(&options.pack)?;
    let pool = connect().await?;
    let count = options.sample.min(index.len()).max(1);
    let (mut checked, mut mismatched, mut missing) = (0_u64, 0_u64, 0_u64);
    for k in 0..count {
        let i = k * index.len() / count;
        let Some((id, offset, len)) = index.entry(i) else {
            break;
        };
        let id = Uuid::from_u128(id).hyphenated().to_string();
        let mut data = vec![0_u8; len as usize];
        {
            use std::os::unix::fs::FileExt;
            pack.read_exact_at(&mut data, offset)?;
        }
        let expected: Option<Vec<u8>> = sqlx::query_scalar(
            "SELECT data FROM image_objects WHERE id = $1 AND blob_external = false ORDER BY created_at LIMIT 1",
        )
        .bind(&id)
        .fetch_optional(&pool)
        .await?;
        checked += 1;
        match expected {
            Some(expected) if expected == data => {}
            Some(_) => {
                mismatched += 1;
                eprintln!("mismatch {id}");
            }
            None => {
                missing += 1;
                eprintln!("missing in db {id}");
            }
        }
    }
    pool.close().await;
    println!(
        "{}",
        serde_json::json!({"entries":index.len(),"pack_bytes":index.pack_len,"checked":checked,"mismatched":mismatched,"missing_in_db":missing})
    );
    Ok(if mismatched + missing == 0 { 0 } else { 1 })
}

fn prune(options: &Options) -> anyhow::Result<i32> {
    let index = load_index(&options.pack)?;
    let cache = open_cache(&options.cache_dir)?;
    let (mut scanned, mut removed, mut bytes) = (0_u64, 0_u64, 0_u64);
    for entry in fs::read_dir(&options.cache_dir)? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        scanned += 1;
        let Some(id) = canonical_uuid(name) else {
            continue;
        };
        if index.lookup(id).is_none() {
            continue;
        }
        bytes += entry.metadata().map(|m| m.len()).unwrap_or(0);
        if options.dry_run || unlink_cached(&cache, name)? {
            removed += 1;
        }
    }
    println!(
        "{}",
        serde_json::json!({"dry_run":options.dry_run,"scanned":scanned,"packed_cache_files":removed,"bytes":bytes})
    );
    Ok(0)
}

fn status(options: &Options) -> anyhow::Result<i32> {
    let pack = &options.pack;
    let size = |path: &Path| fs::metadata(path).map(|m| m.len()).ok();
    let journal = read_journal(&journal_path(pack)).unwrap_or_default();
    let index = load_index(pack).ok();
    let ids: HashSet<&str> = journal.iter().map(|e| e.id.as_str()).collect();
    println!(
        "{}",
        serde_json::json!({
            "pack": pack, "pack_bytes": size(pack), "index_bytes": size(&index_path(pack)),
            "index_entries": index.as_ref().map(Index::len),
            "partial_bytes": size(&partial_path(pack)), "journal_entries": journal.len(), "journal_unique_ids": ids.len(),
            "free_bytes": free_bytes(pack.parent().unwrap())?,
        })
    );
    Ok(0)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let options = options()?;
    let code = match options.command.as_str() {
        "build" => build(&options).await?,
        "verify" => verify(&options).await?,
        "prune" => prune(&options)?,
        "status" => status(&options)?,
        other => bail!("unknown command: {other} (build|verify|prune|status)"),
    };
    std::process::exit(code);
}
