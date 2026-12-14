use rust_linux_native::{Command, Error};

#[test]
fn passes_arguments_without_a_shell_and_starts_each_command_clean() -> Result<(), Error> {
    let out = Command::new("sh")
        .args([
            "-c",
            r#"printf '%s|%s|%s' "$1" "$2" "$3"; touch /tmp/only-here"#,
            "sh",
        ])
        .arg("")
        .arg("a\nb")
        .arg("$(id) *")
        .output()?;
    assert_eq!(out.exit_code, 0);
    assert_eq!(out.stdout, b"|a\nb|$(id) *");
    let clean = Command::new("test")
        .args(["!", "-e", "/tmp/only-here"])
        .output()?;
    assert_eq!(clean.exit_code, 0);
    Ok(())
}

#[test]
fn rejects_nuls_in_argument_before_boot() {
    assert!(matches!(
        Command::new("echo").arg("a\0b").output(),
        Err(Error::InvalidArgument)
    ));
}
