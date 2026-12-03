//! 派生imgcacheの孤児だけを回収する。DB行・耐久blob・PGファイルは変更しない。
use std::collections::HashSet;
use std::ffi::CString;
use std::fs::{self, File, Metadata};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{Context, bail, ensure};
use isureal::image_cache::{CLEANUP_LOCK_ID, available_bytes};
use sqlx::postgres::PgPoolOptions;
use uuid::Uuid;

struct Options {
    directory: PathBuf,
    apply: bool,
    min_age: Duration,
    tmp_age: Duration,
    min_free: u64,
    max_cache: u64,
    max_files: usize,
}

fn options() -> anyhow::Result<Options> {
    let mut options = Options {
        directory: PathBuf::from("/home/isucon/webapp/imgcache"),
        apply: false,
        min_age: Duration::from_secs(600),
        tmp_age: Duration::from_secs(3600),
        min_free: 4 * 1024 * 1024 * 1024,
        max_cache: 32 * 1024 * 1024 * 1024,
        max_files: 250_000,
    };
    let mut arguments = std::env::args().skip(1);
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--apply" => options.apply = true,
            "--dry-run" => options.apply = false,
            "--help" => {
                println!(
                    "cache-cleanup [--dry-run|--apply] [--cache-dir PATH/webapp/imgcache] [--min-age-seconds N] [--tmp-age-seconds N] [--min-free-bytes N] [--max-cache-bytes N] [--max-files N]\nDefault: dry-run. Only old UUID files absent from image_objects and old UUID.tmp-UUID files are eligible. Live images, symlinks, unknown names and subdirectories are retained. Limits that cannot be reached safely exit with code 2. Uses ISUREAL_DB_* without printing credentials."
                );
                std::process::exit(0);
            }
            "--cache-dir" => {
                options.directory = arguments.next().context("missing cache directory")?.into();
            }
            "--min-age-seconds" => {
                options.min_age =
                    Duration::from_secs(arguments.next().context("missing age")?.parse()?);
            }
            "--tmp-age-seconds" => {
                options.tmp_age =
                    Duration::from_secs(arguments.next().context("missing tmp age")?.parse()?);
            }
            "--min-free-bytes" => {
                options.min_free = arguments.next().context("missing free space")?.parse()?
            }
            "--max-cache-bytes" => {
                options.max_cache = arguments.next().context("missing cache limit")?.parse()?
            }
            "--max-files" => {
                options.max_files = arguments.next().context("missing file limit")?.parse()?
            }
            _ => bail!("unknown option: {argument}"),
        }
    }
    ensure!(options.max_files > 0, "max-files must be positive");
    // 0は隔離fixtureで使える。production timerは常に既定の猶予を使う。
    Ok(options)
}

fn canonical_id(name: &str) -> bool {
    Uuid::parse_str(name).is_ok_and(|id| id.to_string() == name)
}

fn temporary(name: &str) -> bool {
    name.split_once(".tmp-")
        .is_some_and(|(id, suffix)| canonical_id(id) && canonical_id(suffix))
}

fn old_enough(metadata: &Metadata, now: SystemTime, age: Duration) -> bool {
    metadata
        .modified()
        .ok()
        .and_then(|modified| now.duration_since(modified).ok())
        .is_some_and(|elapsed| elapsed >= age)
}

struct Candidate {
    name: String,
    metadata: Metadata,
    temporary: bool,
}

fn open_cache(path: &Path) -> anyhow::Result<(PathBuf, File)> {
    ensure!(
        !fs::symlink_metadata(path)?.file_type().is_symlink(),
        "cache root must not be a symlink"
    );
    let path = fs::canonicalize(path)?;
    ensure!(
        path.file_name().is_some_and(|name| name == "imgcache")
            && path
                .parent()
                .and_then(Path::file_name)
                .is_some_and(|name| name == "webapp"),
        "refusing a root outside PATH/webapp/imgcache"
    );
    let directory = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(&path)?;
    // SAFETY: a live directory fd is supplied; flock does not dereference pointers.
    ensure!(
        unsafe { libc::flock(directory.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } == 0,
        "another Cleanup owns this directory"
    );
    Ok((path, directory))
}

/// unlinkat is relative to the held directory, even if a parent is renamed.
#[allow(clippy::unnecessary_cast)] // libc::statの整数幅はLinuxとDarwinで異なる。
fn remove_unchanged(directory: &File, candidate: &Candidate) -> anyhow::Result<bool> {
    let name = CString::new(candidate.name.as_str())?;
    let mut current = std::mem::MaybeUninit::<libc::stat>::uninit();
    // SAFETY: name is a single validated component; current has writable stat storage.
    if unsafe {
        libc::fstatat(
            directory.as_raw_fd(),
            name.as_ptr(),
            current.as_mut_ptr(),
            libc::AT_SYMLINK_NOFOLLOW,
        )
    } != 0
    {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(false);
        }
        return Err(error.into());
    }
    // SAFETY: fstatat initialized current on success.
    let current = unsafe { current.assume_init() };
    if current.st_mode & libc::S_IFMT != libc::S_IFREG
        || current.st_ino as u64 != candidate.metadata.ino()
        || current.st_dev as u64 != candidate.metadata.dev()
        || current.st_size as u64 != candidate.metadata.len()
        || current.st_mtime as i64 != candidate.metadata.mtime()
    {
        return Ok(false);
    }
    // SAFETY: unlinkat unlinks this component and never follows a symlink target.
    if unsafe { libc::unlinkat(directory.as_raw_fd(), name.as_ptr(), 0) } != 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::NotFound {
            return Ok(false);
        }
        return Err(error.into());
    }
    Ok(true)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let options = options()?;
    let (path, directory) = open_cache(&options.directory)?;
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&isureal::config_from_env().database_dsn())
        .await
        .map_err(|_| anyhow::anyhow!("Cleanup database connection failed; no files removed"))?;
    sqlx::query("SET statement_timeout = '5s'")
        .execute(&pool)
        .await?;
    let now = SystemTime::now();
    let mut candidates = Vec::with_capacity(512);
    let mut total_bytes = 0_u64;
    let mut eligible_bytes = 0_u64;
    let mut eligible_files = 0_usize;
    let mut removed_bytes = 0_u64;
    let mut removed_files = 0_usize;

    // On Linux, enumerate the opened directory instead of resolving its parent again.
    #[cfg(target_os = "linux")]
    let scan_path = PathBuf::from(format!("/proc/self/fd/{}", directory.as_raw_fd()));
    #[cfg(not(target_os = "linux"))]
    let scan_path = path.clone();
    let mut entries = fs::read_dir(scan_path)?;
    loop {
        candidates.clear();
        let mut scanned = 0;
        for entry in entries.by_ref().take(512) {
            scanned += 1;
            let entry = entry?;
            let metadata = match entry.path().symlink_metadata() {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                Err(error) => return Err(error.into()),
            };
            if !metadata.is_file() {
                continue;
            }
            total_bytes = total_bytes.saturating_add(metadata.len());
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            let is_tmp = temporary(&name);
            if !(canonical_id(&name) || is_tmp)
                || !old_enough(
                    &metadata,
                    now,
                    if is_tmp {
                        options.tmp_age
                    } else {
                        options.min_age
                    },
                )
            {
                continue;
            }
            candidates.push(Candidate {
                name,
                metadata,
                temporary: is_tmp,
            });
        }
        // Empty candidate batches may still contain live/young/unknown entries.
        if !candidates.is_empty() {
            let mut tx = pool.begin().await?;
            let locked: bool = sqlx::query_scalar("SELECT pg_try_advisory_xact_lock_shared($1)")
                .bind(CLEANUP_LOCK_ID)
                .fetch_one(&mut *tx)
                .await?;
            ensure!(locked, "initialize is active; Cleanup stopped");
            let ids: Vec<&str> = candidates
                .iter()
                .filter(|item| !item.temporary)
                .map(|item| item.name.as_str())
                .collect();
            let live: HashSet<String> = sqlx::query_scalar::<_, String>(
                "SELECT DISTINCT id FROM image_objects WHERE id = ANY($1::varchar[])",
            )
            .bind(ids)
            .fetch_all(&mut *tx)
            .await?
            .into_iter()
            .collect();
            for candidate in &candidates {
                if live.contains(&candidate.name) {
                    continue;
                }
                eligible_files += 1;
                eligible_bytes = eligible_bytes.saturating_add(candidate.metadata.len());
                if options.apply
                    && removed_files < options.max_files
                    && remove_unchanged(&directory, candidate)?
                {
                    removed_files += 1;
                    removed_bytes = removed_bytes.saturating_add(candidate.metadata.len());
                }
            }
            tx.commit().await?;
        }
        if scanned < 512 {
            break;
        }
    }
    let free = available_bytes(&path).context("cannot read filesystem free space")?;
    let remaining = total_bytes.saturating_sub(removed_bytes);
    println!(
        "{}",
        serde_json::json!({"apply":options.apply,"cache_bytes":total_bytes,"eligible_files":eligible_files,"eligible_bytes":eligible_bytes,"removed_files":removed_files,"removed_bytes":removed_bytes,"remaining_cache_bytes":remaining,"free_bytes":free,"min_free_bytes":options.min_free,"max_cache_bytes":options.max_cache})
    );
    pool.close().await;
    if free < options.min_free || remaining > options.max_cache {
        std::process::exit(2);
    }
    Ok(())
}

#[cfg(test)]
#[path = "cache-cleanup/tests.rs"]
mod tests;
