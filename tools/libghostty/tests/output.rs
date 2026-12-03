use std::process::Command;

#[test]
fn prints_the_screen_after_the_second_line_is_replaced() -> std::io::Result<()> {
    let output = Command::new(env!("CARGO_BIN_EXE_libghostty-vt-demo"))
        .arg("--demo")
        .output()?;
    assert!(output.status.success(), "{:?}", output.stderr);
    assert_eq!(output.stdout, b"Hello from Rust!\nReady\n");
    Ok(())
}
