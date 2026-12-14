use rust_linux_native::{Config, Image, Machine};
#[test]
#[ignore = "pulls a public linux/arm64 image"]
fn alpine() -> Result<(), Box<dyn std::error::Error>> {
    let img = Image::pull("alpine:3.21")?;
    let vm = Machine::boot(Config {
        image: Some(img),
        ..Config::default()
    })?;
    let result = vm.exec("cat", ["/etc/alpine-release"])?;
    assert!(result.stdout.starts_with(b"3.21."), "{result:?}");
    Ok(())
}
