use std::process::Command;

#[test]
fn boots_linux_and_propagates_guest_status() -> std::io::Result<()> {
    let output = Command::new(env!("CARGO_BIN_EXE_rust-linux-native"))
        .args([
            "sh",
            "-c",
            "uname -sm && cat /proc/sys/kernel/osrelease && printf '%s' \"$1\"; exit 23",
            "sh",
            "a b'$(echo unsafe)",
        ])
        .output()?;
    assert_eq!(
        output.status.code(),
        Some(23),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(output.stdout, b"Linux aarch64\n7.3.4+\na b'$(echo unsafe)");
    Ok(())
}

#[test]
fn boot_log_is_optional_and_streams_are_binary() -> std::io::Result<()> {
    let output = Command::new(env!("CARGO_BIN_EXE_rust-linux-native"))
        .args([
            "--boot-log",
            "--",
            "sh",
            "-c",
            r"printf '\000\377\036\n'; printf 'guest error\n' >&2",
        ])
        .output()?;
    let log = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{log}");
    assert!(log.contains("Linux version 7.3.4+"), "{log}");
    assert!(log.ends_with("guest error\n"), "{log}");
    assert_eq!(output.stdout, [0, 255, 30, 10]);
    Ok(())
}

#[test]
fn missing_program_prints_usage() -> std::io::Result<()> {
    let output = Command::new(env!("CARGO_BIN_EXE_rust-linux-native")).output()?;
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stderr.starts_with(b"usage: rust-linux-native "));
    Ok(())
}

#[test]
fn run_busybox_streams_stdin_and_supports_options() -> Result<(), Box<dyn std::error::Error>> {
    use std::{io::Write, process::Stdio};
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_rust-linux-native"));
    let mut child = cmd
        .env_clear()
        .args([
            "run",
            "-m",
            "128",
            "-e",
            "A=a b",
            "-w",
            "/tmp",
            "-",
            "sh",
            "-c",
            r#"printf '%s|%s|' "$A" "$PWD"; cat; echo error >&2; exit 31"#,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    child.stdin.take().expect("stdin").write_all(&[0, 1, 255])?;
    let result = child.wait_with_output()?;
    assert_eq!(result.status.code(), Some(31), "{result:?}");
    assert_eq!(result.stdout, b"a b|/tmp|\0\x01\xff");
    assert_eq!(result.stderr, b"error\n");
    Ok(())
}
