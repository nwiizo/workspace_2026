use std::io::{Read, Write};
use std::time::{Duration, Instant};

use pty_process::{Size, blocking};
use rustix::event::{PollFd, PollFlags, poll};

fn read_until(pty: &mut blocking::Pty, expected: &str) -> std::io::Result<()> {
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut output = Vec::new();
    let mut buf = [0; 4096];
    while !output
        .windows(expected.len())
        .any(|part| part == expected.as_bytes())
    {
        let timeout = deadline
            .saturating_duration_since(Instant::now())
            .try_into()
            .unwrap();
        let mut fds = [PollFd::new(pty, PollFlags::IN)];
        if poll(&mut fds, Some(&timeout))? == 0 || Instant::now() >= deadline {
            break;
        }
        match pty.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => output.extend_from_slice(&buf[..n]),
            Err(e) if e.raw_os_error() == Some(rustix::io::Errno::IO.raw_os_error()) => break,
            Err(e) => return Err(e),
        }
    }
    assert!(
        output
            .windows(expected.len())
            .any(|part| part == expected.as_bytes()),
        "missing {expected:?} in {:?}",
        String::from_utf8_lossy(&output)
    );
    Ok(())
}

#[test]
fn executes_a_command_in_an_interactive_shell() -> Result<(), Box<dyn std::error::Error>> {
    let (mut pty, pts) = blocking::open()?;
    pty.resize(Size::new(12, 60))?;
    let mut child = blocking::Command::new(env!("CARGO_BIN_EXE_libghostty-vt-demo"))
        .arg("--tty")
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("SHELL", "/bin/sh")
        .env("PS1", "test-shell> ")
        .spawn(pts)?;
    read_until(&mut pty, "test-shell>")?;
    pty.write_all(b"echo result=$((19 * 23))\r")?;
    read_until(&mut pty, "result=437")?;
    pty.resize(Size::new(16, 72))?;
    pty.write_all(b"stty size\r")?;
    read_until(&mut pty, "16 72")?;
    pty.write_all(b"exit 7\r")?;
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(status) = child.try_wait()? {
            assert_eq!(status.code(), Some(7));
            return Ok(());
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            panic!("the terminal did not exit with the shell");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}
