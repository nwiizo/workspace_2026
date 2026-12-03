use super::*;
use std::os::unix::fs::symlink;

struct Fixture {
    root: PathBuf,
    cache: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("isureal-cleanup-contract-{}", Uuid::new_v4()));
        let cache = root.join("webapp/imgcache");
        fs::create_dir_all(&cache).unwrap();
        Self { root, cache }
    }

    fn candidate(&self, name: &str) -> Candidate {
        let path = self.cache.join(name);
        fs::write(&path, b"old-cache").unwrap();
        Candidate {
            name: name.to_owned(),
            metadata: fs::symlink_metadata(path).unwrap(),
            temporary: false,
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn canonical_uuid_names_exclude_unknown_and_traversal() {
    let id = "01234567-89ab-4cde-8012-3456789abcde";
    assert!(canonical_id(id));
    for name in [
        "",
        "..",
        "../blobstore",
        "abc",
        "0123456789ab4cde80123456789abcde",
        "01234567-89AB-4CDE-8012-3456789ABCDE",
    ] {
        assert!(!canonical_id(name), "unexpected accepted name {name}");
    }
    assert!(temporary(&format!("{id}.tmp-{id}")));
    for name in [
        format!("{id}.tmp-unknown"),
        format!("unknown.tmp-{id}"),
        format!("{id}.tmp-{id}.more"),
        format!("{id}.tmp-../blobstore"),
    ] {
        assert!(!temporary(&name), "unexpected accepted tmp name {name}");
    }
}

#[test]
fn age_uses_modified_time_and_rejects_future_files() {
    let fixture = Fixture::new();
    let candidate = fixture.candidate("01234567-89ab-4cde-8012-3456789abcde");
    let modified = candidate.metadata.modified().unwrap();
    assert!(!old_enough(
        &candidate.metadata,
        modified,
        Duration::from_secs(1)
    ));
    assert!(old_enough(
        &candidate.metadata,
        modified + Duration::from_secs(600),
        Duration::from_secs(600)
    ));
    assert!(!old_enough(
        &candidate.metadata,
        modified - Duration::from_secs(1),
        Duration::ZERO
    ));
}

#[test]
fn cache_root_must_be_named_and_cannot_be_symlink() {
    let fixture = Fixture::new();
    let outside = fixture.root.join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("marker"), b"keep").unwrap();
    assert!(open_cache(&outside).is_err());
    fs::remove_dir(&fixture.cache).unwrap();
    symlink(&outside, &fixture.cache).unwrap();
    assert!(open_cache(&fixture.cache).is_err());
    assert_eq!(fs::read(outside.join("marker")).unwrap(), b"keep");
}

#[test]
fn held_directory_excludes_concurrent_cleanup() {
    let fixture = Fixture::new();
    let (_, first) = open_cache(&fixture.cache).unwrap();
    assert!(open_cache(&fixture.cache).is_err());
    drop(first);
    assert!(open_cache(&fixture.cache).is_ok());
}

#[test]
fn removes_only_the_unchanged_selected_regular_file() {
    let fixture = Fixture::new();
    let candidate = fixture.candidate("01234567-89ab-4cde-8012-3456789abcde");
    fs::write(fixture.cache.join("marker"), b"keep").unwrap();
    let (_, directory) = open_cache(&fixture.cache).unwrap();
    assert!(remove_unchanged(&directory, &candidate).unwrap());
    assert!(!fixture.cache.join(&candidate.name).exists());
    assert!(!remove_unchanged(&directory, &candidate).unwrap());
    assert_eq!(fs::read(fixture.cache.join("marker")).unwrap(), b"keep");
}

#[test]
fn atomic_replacement_is_preserved() {
    let fixture = Fixture::new();
    let candidate = fixture.candidate("01234567-89ab-4cde-8012-3456789abcde");
    let replacement = fixture.cache.join("replacement.tmp");
    fs::write(&replacement, b"new-cache").unwrap();
    File::open(&replacement)
        .unwrap()
        .set_modified(candidate.metadata.modified().unwrap())
        .unwrap();
    fs::rename(&replacement, fixture.cache.join(&candidate.name)).unwrap();
    let (_, directory) = open_cache(&fixture.cache).unwrap();
    assert!(!remove_unchanged(&directory, &candidate).unwrap());
    assert_eq!(
        fs::read(fixture.cache.join(&candidate.name)).unwrap(),
        b"new-cache"
    );
}

#[test]
fn replacement_symlink_never_deletes_its_external_target() {
    let fixture = Fixture::new();
    let candidate = fixture.candidate("01234567-89ab-4cde-8012-3456789abcde");
    let outside = fixture.root.join("blob-marker");
    fs::write(&outside, b"durable").unwrap();
    fs::remove_file(fixture.cache.join(&candidate.name)).unwrap();
    symlink(&outside, fixture.cache.join(&candidate.name)).unwrap();
    let (_, directory) = open_cache(&fixture.cache).unwrap();
    assert!(!remove_unchanged(&directory, &candidate).unwrap());
    assert!(
        fs::symlink_metadata(fixture.cache.join(&candidate.name))
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read(outside).unwrap(), b"durable");
}

#[test]
fn directory_replacement_does_not_redirect_unlink() {
    let fixture = Fixture::new();
    let candidate = fixture.candidate("01234567-89ab-4cde-8012-3456789abcde");
    let (_, directory) = open_cache(&fixture.cache).unwrap();
    let renamed = fixture.root.join("original-cache");
    fs::rename(&fixture.cache, &renamed).unwrap();
    fs::create_dir(&fixture.cache).unwrap();
    fs::write(fixture.cache.join(&candidate.name), b"other").unwrap();
    assert!(remove_unchanged(&directory, &candidate).unwrap());
    assert!(!renamed.join(&candidate.name).exists());
    assert_eq!(
        fs::read(fixture.cache.join(&candidate.name)).unwrap(),
        b"other"
    );
}

#[test]
fn cache_write_child() {
    let Ok(mode) = std::env::var("ISUREAL_CLEANUP_CONTRACT_CHILD") else {
        return;
    };
    if mode == "partial" {
        let limit = libc::rlimit {
            rlim_cur: 1024,
            rlim_max: 1024,
        };
        // The limit and signal change are confined to this dedicated subprocess.
        assert_eq!(unsafe { libc::setrlimit(libc::RLIMIT_FSIZE, &limit) }, 0);
        unsafe {
            libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
        }
    }
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(isureal::image_cache::write(
        "01234567-89ab-4cde-8012-3456789abcde",
        &[0x5a; 4096],
    ));
}

fn write_in_child(fixture: &Fixture, mode: &str, min_free: u64) {
    let result = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "tests::cache_write_child", "--nocapture"])
        .env("ISUREAL_CLEANUP_CONTRACT_CHILD", mode)
        .env("ISUREAL_IMAGE_CACHE_DIR", &fixture.cache)
        .env("ISUREAL_IMAGE_CACHE_WRITE", "1")
        .env("ISUREAL_IMAGE_CACHE_MIN_FREE_BYTES", min_free.to_string())
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "child failed: {}",
        String::from_utf8_lossy(&result.stderr)
    );
}

#[test]
fn cache_writer_respects_free_space_guard_in_isolated_process() {
    let fixture = Fixture::new();
    write_in_child(&fixture, "normal", u64::MAX);
    assert_eq!(fs::read_dir(&fixture.cache).unwrap().count(), 0);
    write_in_child(&fixture, "normal", 0);
    assert_eq!(
        fs::read(fixture.cache.join("01234567-89ab-4cde-8012-3456789abcde")).unwrap(),
        vec![0x5a; 4096]
    );
}

#[test]
fn partial_cache_write_failure_removes_temporary_file() {
    let fixture = Fixture::new();
    write_in_child(&fixture, "partial", 0);
    let residual: Vec<_> = fs::read_dir(&fixture.cache)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert!(
        residual.is_empty(),
        "partial write leaked cache files: {residual:?}"
    );
}
