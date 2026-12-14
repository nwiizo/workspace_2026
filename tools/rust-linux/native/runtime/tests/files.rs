use rust_linux_native::{Error, Machine};

#[test]
fn file_api_observes_programs_and_roundtrips_an_archive() -> Result<(), Error> {
    let vm = Machine::new()?;
    let fs = vm.fs();
    assert!(fs.read("../etc/passwd").is_err());
    assert!(fs.read("tmp/../etc/passwd").is_err());
    fs.create_dir_all("tmp/work")?;
    let name = "tmp/work/a ';$\n";
    fs.write(name, [0, 255, 22])?;
    fs.set_permissions(name, 0o640)?;
    fs.hard_link(name, "tmp/work/alias")?;
    fs.symlink("alias", "tmp/work/link")?;
    assert_eq!(fs.read_link("tmp/work/link")?, "alias");
    assert!(fs.symlink_metadata("tmp/work/link")?.is_symlink());
    assert_eq!(fs.metadata("tmp/work/link")?.mode & 0o777, 0o640);
    assert_eq!(
        fs.metadata(name)?.inode,
        fs.metadata("tmp/work/alias")?.inode
    );
    assert_eq!(fs.read_dir("tmp/work")?.len(), 3);
    fs.rename(name, "tmp/work/renamed")?;
    assert_eq!(vm.exec("cat", ["/tmp/work/renamed"])?.stdout, [0, 255, 22]);
    vm.exec("sh", ["-c", "printf hi >/tmp/work/report"])?;
    assert_eq!(fs.read_to_string("tmp/work/report")?, "hi");
    let mut archive = Vec::new();
    vm.copy_from("/tmp/work", &mut archive)?;
    vm.copy_to("/tmp/new", &archive[..])?;
    assert_eq!(fs.read("tmp/new/work/alias")?, [0, 255, 22]);
    fs.remove_file("tmp/work/report")?;
    assert!(fs.read("tmp/work/report").is_err());
    Ok(())
}
