use rust_linux_native::{Config, Image, Machine};

#[test]
fn image_metadata_and_embedded_bytes() -> Result<(), Box<dyn std::error::Error>> {
    let base = Machine::new()?;
    let mut tar = Vec::new();
    base.copy_from("/bin", &mut tar)?;
    let mut img = Image::from_tar(&tar[..])?;
    img.entrypoint = vec!["/bin/sh".into(), "-c".into()];
    img.cmd = vec![r#"printf '%s|%s' "$VALUE" "$PWD""#.into()];
    img.work_dir = "/bin".into();
    img.env.insert("VALUE".into(), "image".into());
    img.healthcheck = vec!["CMD-SHELL".into(), "test -f /example".into()];
    let mut bytes = Vec::new();
    img.write_to(&mut bytes)?;
    let image = Image::read(&bytes[..])?;
    let vm = Machine::boot(Config {
        image: Some(image),
        ..Config::default()
    })?;
    let out = vm.entrypoint([] as [&str; 0])?.output()?;
    assert_eq!(out.stdout, b"image|/bin", "{out:?}");
    let out = vm
        .entrypoint(["echo $VALUE"])?
        .env("VALUE", "override")
        .output()?;
    assert_eq!(out.stdout, b"override\n", "{out:?}");
    let out = vm.command("/bin/id").arg("-u").user("123:456").output()?;
    assert_eq!(out.stdout, b"123\n", "{out:?}");
    vm.fs().write("/example", "test")?;
    assert_eq!(vm.exec("/bin/cat", ["/example"])?.stdout, b"test");
    vm.wait_healthy(std::time::Duration::from_secs(5))?;
    let mut bytes = Vec::new();
    vm.snapshot()?.write_to(&mut bytes)?;
    let restored = rust_linux_native::Snapshot::read_from(&bytes[..])?.restore()?;
    assert_eq!(
        restored.entrypoint([] as [&str; 0])?.output()?.stdout,
        b"image|/bin"
    );
    assert_eq!(restored.fs().read("/example")?, b"test");
    Ok(())
}
