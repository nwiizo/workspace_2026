use rust_linux_native::{Config, Machine, Mount};
use std::{fs, time::Duration};
#[test]
fn live_directories_honor_read_only_and_share_writes() -> Result<(), Box<dyn std::error::Error>> {
    let root = tempfile::tempdir()?;
    let shared = root.path().join("shared");
    fs::create_dir(&shared)?;
    fs::write(root.path().join("private"), "not exported")?;
    fs::write(shared.join("data"), "first")?;
    std::os::unix::fs::symlink("../private", shared.join("escape"))?;
    let rejected = Machine::boot(Config {
        mounts: vec![Mount::new(&shared, "/usr/bin")?.writable()],
        programs: vec![rust_linux_native::Program::new("example", |_| Ok(0))?],
        ..Config::default()
    });
    assert!(matches!(
        rejected,
        Err(rust_linux_native::Error::Configuration(_))
    ));
    assert!(!shared.join("example").exists());
    let vm = Machine::boot(Config {
        mounts: vec![
            Mount::new(&shared, "/view")?,
            Mount::new(&shared, "/work")?.writable(),
        ],
        boot_timeout: Duration::from_secs(12),
        timeout: Some(Duration::from_secs(10)),
        ..Default::default()
    })?;
    assert_eq!(vm.fs().read("/view/data")?, b"first");
    assert_eq!(vm.fs().read_dir("/view")?, ["data", "escape"]);
    assert!(vm.fs().read("/view/escape").is_err());
    assert!(vm.fs().write("/view/data", "blocked").is_err());
    fs::write(shared.join("data"), "other")?;
    assert_eq!(vm.fs().read("/work/data")?, b"other");
    vm.fs().write("/work/data", "edited")?;
    assert_eq!(fs::read(shared.join("data"))?, b"edited");
    vm.fs().create_dir("/work/folder")?;
    vm.fs().write("/work/folder/file", b"new")?;
    vm.fs().rename("/work/folder/file", "/work/result")?;
    assert_eq!(fs::read(shared.join("result"))?, b"new");
    vm.fs().remove_file("/work/result")?;
    assert!(!shared.join("result").exists());
    Ok(())
}
