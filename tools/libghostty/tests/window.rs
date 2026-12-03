use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
#[ignore = "opens a window in the current desktop session"]
fn default_launch_runs_a_shell_without_a_host_terminal() -> std::io::Result<()> {
    let mut child = Command::new(env!("CARGO_BIN_EXE_libghostty-vt-demo"))
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("SHELL", "/bin/sh")
        .env(
            "ENV",
            concat!(env!("CARGO_MANIFEST_DIR"), "/tests/window-shell.sh"),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()?;
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(status) = child.try_wait()? {
            assert_eq!(status.code(), Some(37));
            return Ok(());
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            panic!("GUI did not return the shell's exit status");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}
