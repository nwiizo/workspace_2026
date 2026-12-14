use std::process::Command;

#[test]
fn runs_the_embedded_image_with_an_empty_home() -> std::io::Result<()> {
    let home = tempfile::tempdir()?;
    let out = Command::new(env!("CARGO_BIN_EXE_rust-linux-standalone"))
        .env_clear()
        .env("HOME", home.path())
        .current_dir(home.path())
        .args([
            "sh",
            "-c",
            "uname -sm; cat /etc/alpine-release; printf error >&2; exit 23",
        ])
        .output()?;
    assert_eq!(out.status.code(), Some(23), "{out:?}");
    assert!(out.stdout.starts_with(b"Linux aarch64\n3.21."), "{out:?}");
    assert_eq!(out.stderr, b"error");
    Ok(())
}
