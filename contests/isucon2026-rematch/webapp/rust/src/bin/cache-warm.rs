//! 初期データの画像本体を派生imgcacheへ前もって書く。DB行・耐久blob・PGファイルは変更しない（読むだけ）。
//! 画像 GET のミス（#50987 で image_blob::load 6377回・44秒）の大半は、過去の走行で一度も取得されていない
//! 初期データの小さな画像の初回アクセスだった。初期画像は初期化で消えず内容も変わらないので、ベンチの合間に
//! 書いておけば次の走行から X-Accel-Redirect で返せる。Cleanup は image_objects に有る ID を消さない。
use std::ffi::CString;
use std::fs::{self, File};
use std::io::Write;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use chrono::{DateTime, Utc};
use isureal::image_cache::CLEANUP_LOCK_ID;
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

struct Options {
    directory: PathBuf,
    apply: bool,
    min_free: u64,
    max_bytes: u64,
    batch: i64,
}

fn options() -> anyhow::Result<Options> {
    let mut options = Options {
        directory: PathBuf::from("/home/isucon/webapp/imgcache"),
        apply: false,
        // 走行中のアップロード（1走行で約1〜3GB）と app の4GiB下限の分を残す
        min_free: 8 * 1024 * 1024 * 1024,
        max_bytes: 8 * 1024 * 1024 * 1024,
        batch: 500,
    };
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--apply" => options.apply = true,
            "--dry-run" => options.apply = false,
            "--help" => {
                println!(
                    "cache-warm [--dry-run|--apply] [--cache-dir PATH/webapp/imgcache] [--min-free-bytes N] [--max-bytes N] [--batch N]\nDefault: dry-run. Writes bodies of initial-data images (created_at <= initial_data_boundary, blob_external=false) that are not yet cached, via tmp+rename. Stops before free space drops below min-free-bytes or after max-bytes written; rerun to continue. Never run during a benchmark. Uses ISUREAL_DB_* without printing credentials."
                );
                std::process::exit(0);
            }
            "--cache-dir" => {
                options.directory = arguments.next().context("missing cache directory")?.into();
            }
            "--min-free-bytes" => {
                options.min_free = arguments.next().context("missing free space")?.parse()?
            }
            "--max-bytes" => {
                options.max_bytes = arguments.next().context("missing byte limit")?.parse()?
            }
            "--batch" => options.batch = arguments.next().context("missing batch")?.parse()?,
            _ => bail!("unknown option: {argument}"),
        }
    }
    ensure!(
        (1..=5000).contains(&options.batch),
        "batch must be 1..=5000"
    );
    Ok(options)
}

/// cache-cleanup と同じ root の制約と排他（同時に Cleanup と走らせない）
fn open_cache(path: &Path) -> anyhow::Result<(PathBuf, File)> {
    ensure!(
        !fs::symlink_metadata(path)?.file_type().is_symlink(),
        "cache root must not be a symlink"
    );
    // 先に開いて fd を固定し、その fd が指す実際の directory で root の制約を確かめる（検査と open の間の差替えを防ぐ）
    let directory = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    #[cfg(target_os = "linux")]
    let path = fs::read_link(format!("/proc/self/fd/{}", directory.as_raw_fd()))?;
    #[cfg(not(target_os = "linux"))]
    let path = fs::canonicalize(path)?;
    ensure!(
        path.file_name().is_some_and(|name| name == "imgcache")
            && path
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == "webapp"),
        "refusing a root outside PATH/webapp/imgcache"
    );
    // SAFETY: a live directory fd is supplied; flock does not dereference pointers.
    ensure!(
        unsafe { libc::flock(directory.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
        "another Cleanup/warm owns this directory"
    );
    Ok((path, directory))
}

fn canonical_id(id: &str) -> bool {
    Uuid::parse_str(id).is_ok_and(|uuid| uuid.to_string() == id)
}

/// image_cache::write と同じく `<id>.tmp-<uuid>` に書いて rename する（途中の内容を nginx に読ませない）。
/// 古い tmp は cache-cleanup が回収する。
/// 書き込み先は起動時に開いて flock した directory の fd に固定する。保存した Path を解決し直さないので、
/// 起動後に root を別の場所（symlink 等）へ差し替えられても、元の directory の外には書かない
/// （hdymac 検証 try/verify-cache-warm の root 差替え競合への修正）。名前は検査済みの UUID だけ。
fn name(value: &str) -> std::io::Result<CString> {
    CString::new(value).map_err(|_| std::io::Error::other("NUL in file name"))
}

fn cached_at(directory: &File, id: &str) -> std::io::Result<bool> {
    let id = name(id)?;
    let mut stat = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: valid dirfd, NUL-terminated name, writable stat buffer.
    let rc = unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            id.as_ptr(),
            stat.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    };
    if rc == 0 {
        return Ok(true);
    }
    let err = std::io::Error::last_os_error();
    if err.kind() == std::io::ErrorKind::NotFound {
        Ok(false)
    } else {
        Err(err)
    }
}

#[allow(clippy::unnecessary_cast)] // statvfsの整数幅はLinuxとDarwinで異なる。
fn free_bytes_at(directory: &File) -> std::io::Result<u64> {
    let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: valid fd and writable statvfs buffer.
    if unsafe { libc::fstatvfs(directory.as_raw_fd(), stats.as_mut_ptr()) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fstatvfs initialized stats on success.
    let stats = unsafe { stats.assume_init() };
    Ok((stats.f_bavail as u64).saturating_mul(stats.f_frsize as u64))
}

/// image_cache::write と同じく `<id>.tmp-<uuid>` に書いて rename する（途中の内容を nginx に読ませない）。
/// 古い tmp は cache-cleanup が回収する。tmp は O_EXCL|O_NOFOLLOW で新規作成し、既存の symlink を辿らない。
fn write_cached(directory: &File, id: &str, data: &[u8]) -> std::io::Result<()> {
    let target = name(id)?;
    let tmp = name(&format!("{id}.tmp-{}", Uuid::new_v4()))?;
    let dirfd = directory.as_raw_fd();
    // SAFETY: valid dirfd and NUL-terminated relative name; the returned fd is owned below.
    let fd = unsafe {
        libc::openat(
            dirfd,
            tmp.as_ptr(),
            libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            0o644 as libc::c_uint,
        )
    };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: fd was just opened and is owned by this File.
    let mut file = unsafe { File::from_raw_fd(fd) };
    let result = file.write_all(data).and_then(|()| {
        drop(file);
        // SAFETY: both names are relative to the same held dirfd.
        if unsafe { libc::renameat(dirfd, tmp.as_ptr(), dirfd, target.as_ptr()) } == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    });
    if result.is_err() {
        // SAFETY: relative unlink in the held directory.
        unsafe { libc::unlinkat(dirfd, tmp.as_ptr(), 0) };
    }
    result
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let options = options()?;
    let (_path, directory) = open_cache(&options.directory)?;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&isureal::config_from_env().database_dsn())
        .await
        .map_err(|_| anyhow::anyhow!("warm database connection failed; no files written"))?;
    sqlx::query("SET statement_timeout = '30s'")
        .execute(&pool)
        .await?;
    // 画像のパーティションは2024-09以降。PG の timestamptz で表せる値から始める
    let mut cursor: (DateTime<Utc>, String) = (DateTime::UNIX_EPOCH, String::new());
    let (mut scanned, mut cached, mut missing, mut missing_bytes) = (0_u64, 0_u64, 0_u64, 0_u64);
    let (mut written, mut written_bytes) = (0_u64, 0_u64);
    let mut stop = None;
    'batches: loop {
        // 初期化（reset）中は止める。Cleanup と同じ共有のフェンス
        let mut tx = pool.begin().await?;
        let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock_shared($1)")
            .bind(CLEANUP_LOCK_ID)
            .fetch_one(&mut *tx)
            .await?;
        ensure!(locked, "initialize is active; warm stopped");
        let keys: Vec<(String, DateTime<Utc>)> = sqlx::query_as(
            // 主キー (id, created_at) の順で進め、索引の範囲走査にする
            "SELECT id, created_at FROM image_directory \
             WHERE (id, created_at) > ($1, $2) \
               AND created_at <= (SELECT created_at FROM initial_data_boundary) \
             ORDER BY id, created_at LIMIT $3",
        )
        .bind(&cursor.1)
        .bind(cursor.0)
        .bind(options.batch)
        .fetch_all(&mut *tx)
        .await?;
        let Some(last) = keys.last() else {
            tx.commit().await?;
            break;
        };
        cursor = (last.1, last.0.clone());
        scanned += keys.len() as u64;
        let (mut ids, mut created) = (Vec::new(), Vec::new());
        for (id, created_at) in keys {
            if !canonical_id(&id) {
                continue;
            }
            if cached_at(&directory, &id)? {
                cached += 1;
                continue;
            }
            ids.push(id);
            created.push(created_at);
        }
        if ids.is_empty() {
            tx.commit().await?;
            continue;
        }
        if !options.apply {
            let (count, bytes): (i64, Option<i64>) = sqlx::query_as(
                "SELECT count(*), sum(octet_length(i.data))::bigint FROM image_objects i \
                 JOIN unnest($1::varchar[], $2::timestamptz[]) AS k(id, created_at) \
                   ON i.id = k.id AND i.created_at = k.created_at \
                 WHERE i.blob_external = false",
            )
            .bind(&ids)
            .bind(&created)
            .fetch_one(&mut *tx)
            .await?;
            missing += count as u64;
            missing_bytes += bytes.unwrap_or(0) as u64;
            tx.commit().await?;
            continue;
        }
        let rows: Vec<(String, Vec<u8>)> = sqlx::query_as(
            "SELECT i.id, i.data FROM image_objects i \
             JOIN unnest($1::varchar[], $2::timestamptz[]) AS k(id, created_at) \
               ON i.id = k.id AND i.created_at = k.created_at \
             WHERE i.blob_external = false",
        )
        .bind(&ids)
        .bind(&created)
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        for (id, data) in rows {
            missing += 1;
            missing_bytes += data.len() as u64;
            let free = free_bytes_at(&directory).context("cannot read filesystem free space")?;
            if free.saturating_sub(data.len() as u64) < options.min_free {
                stop = Some("min_free");
                break 'batches;
            }
            if written_bytes + data.len() as u64 > options.max_bytes {
                stop = Some("max_bytes");
                break 'batches;
            }
            write_cached(&directory, &id, &data).with_context(|| format!("write {id}"))?;
            written += 1;
            written_bytes += data.len() as u64;
        }
    }
    let free = free_bytes_at(&directory).context("cannot read filesystem free space")?;
    println!(
        "{}",
        serde_json::json!({"apply":options.apply,"scanned":scanned,"already_cached":cached,"missing_seen":missing,"missing_seen_bytes":missing_bytes,"written_files":written,"written_bytes":written_bytes,"stopped_by":stop,"free_bytes":free,"min_free_bytes":options.min_free,"max_bytes":options.max_bytes})
    );
    pool.close().await;
    if stop.is_some() {
        std::process::exit(2);
    }
    Ok(())
}
