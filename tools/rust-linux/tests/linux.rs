use rust_linux::{Error, Linux, Program};
use std::sync::Mutex;

// unkernel-rs caches the compiled module after boot. Concurrent cache misses
// would compile the same kernel once per test thread.
fn boot(start: impl FnOnce() -> Result<Linux, Error>) -> Result<Linux, Error> {
    static BOOT: Mutex<()> = Mutex::new(());
    let _guard = BOOT.lock().expect("guest setup panicked");
    start()
}

#[test]
fn boots_linux_and_preserves_the_exact_argv_and_streams() -> Result<(), Error> {
    let vm = boot(Linux::new)?;
    let out = vm
        .command("sh")
        .args(["-c", "uname -sm && echo hello"])
        .output()?;
    assert_eq!(out.stdout, b"Linux aarch64\nhello\n");
    assert_eq!(out.exit_code, Some(0));
    let out = vm
        .command("sh")
        .args(["-c", r#"printf '%s|%s' "$1" "$2"; cat >&2; exit 23"#, "_"])
        .arg("$(uname) * '")
        .arg("")
        .stdin([0, 0xff])
        .output()?;
    assert_eq!(out.stdout, b"$(uname) * '|");
    assert_eq!(out.stderr, [0, 0xff]);
    assert_eq!(out.exit_code, Some(23));
    Ok(())
}

#[test]
fn rust_command_participates_in_a_guest_pipeline() -> Result<(), Error> {
    let upper = Program::new("rust_upper", |ctx| {
        let mut bytes = Vec::new();
        if ctx.stdin.read_to_end(&mut bytes).is_err() {
            return 1;
        }
        bytes.make_ascii_uppercase();
        i32::from(ctx.stdout.write_all(&bytes).is_err())
    })?;
    let vm = boot(|| Linux::with_programs([upper]))?;
    let out = vm
        .command("sh")
        .args(["-c", "printf hello | rust_upper | cat"])
        .output()?;
    assert_eq!(out.stdout, b"HELLO");
    assert!(out.stderr.is_empty(), "{}", out.stderr_lossy());
    Ok(())
}

#[test]
fn rejects_a_wrong_kernel_before_trying_to_boot() {
    assert!(matches!(
        Linux::from_embedded(b"not wasm", &[]),
        Err(Error::BundleChecksum)
    ));
}

#[test]
#[ignore = "pulls linux/arm64 alpine:3.21 from Docker Hub"]
fn boots_an_oci_image() -> Result<(), Error> {
    let vm = boot(|| Linux::from_image("alpine:3.21"))?;
    let output = vm.command("cat").arg("/etc/alpine-release").output()?;
    assert_eq!(output.exit_code, Some(0));
    assert!(output.stdout.starts_with(b"3.21."), "{output:?}");
    Ok(())
}

#[test]
fn files_persist_only_inside_their_guest() -> Result<(), Error> {
    let vm = boot(Linux::new)?;
    let write = vm
        .command("sh")
        .args(["-c", "printf kept > /tmp/rust-linux"])
        .output()?;
    assert_eq!(write.exit_code, Some(0));
    let read = vm.command("cat").arg("/tmp/rust-linux").output()?;
    assert_eq!(read.stdout, b"kept");

    let other = boot(Linux::new)?;
    let missing = other.command("cat").arg("/tmp/rust-linux").output()?;
    assert_ne!(missing.exit_code, Some(0));
    assert!(missing.stdout.is_empty());
    Ok(())
}

#[test]
fn arguments_cannot_change_the_command_protocol() -> Result<(), Error> {
    let vm = boot(Linux::new)?;
    assert!(matches!(
        vm.command("echo").arg("a\0b").output(),
        Err(Error::Exec(_))
    ));
    assert_eq!(vm.command("echo").arg("ok").output()?.stdout, b"ok\n");
    Ok(())
}
