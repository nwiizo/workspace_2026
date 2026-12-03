use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, ExitCode, ExitStatus};

use ghostty_vt::fmt::{Formatter, FormatterOptions};
use ghostty_vt::{Event, Terminal, TerminalOptions};
use pty_process::blocking::{self, Pty};
use rustix::event::{PollFd, PollFlags, Timespec, poll};
use rustix::io::Errno;
use rustix::termios::{OptionalActions, Termios, tcgetattr, tcgetwinsize, tcsetattr};

use crate::Result;

// Restores the calling terminal even when the PTY or renderer returns an error.
struct HostScreen(Termios);

impl HostScreen {
    fn enter() -> Result<Self> {
        let original = tcgetattr(io::stdin())?;
        let mut raw = original.clone();
        raw.make_raw();
        tcsetattr(io::stdin(), OptionalActions::Now, &raw)?;
        let screen = Self(original);
        io::stdout().write_all(b"\x1b[?1049h\x1b[2J\x1b[H")?;
        io::stdout().flush()?;
        Ok(screen)
    }
}

impl Drop for HostScreen {
    fn drop(&mut self) {
        let mut out = io::stdout().lock();
        let _ = out.write_all(b"\x1b[?25h\x1b[?1049l");
        let _ = out.flush();
        let _ = tcsetattr(io::stdin(), OptionalActions::Now, &self.0);
    }
}

fn dimensions() -> Result<(u16, u16)> {
    let size = tcgetwinsize(io::stdout())?;
    let cols = if size.ws_col == 0 { 80 } else { size.ws_col };
    let rows = if size.ws_row == 0 { 24 } else { size.ws_row };
    Ok((cols, rows))
}

pub(super) fn run() -> Result<ExitCode> {
    if !io::stdin().is_terminal() || !io::stdout().is_terminal() {
        return Err(
            "interactive mode requires a terminal on stdin and stdout (use --demo for the sample)"
                .into(),
        );
    }
    let size = dimensions()?;
    let _screen = HostScreen::enter()?;
    let (mut terminal, mut pty, mut child) = spawn(size.0, size.1)?;
    let result = interact(&mut child, &mut pty, &mut terminal, size);
    drop(pty);
    if result.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    Ok(exit_code(result?))
}

pub(super) fn spawn(cols: u16, rows: u16) -> Result<(Terminal, Pty, Child)> {
    let terminal = Terminal::new(TerminalOptions {
        cols,
        rows,
        max_scrollback: 0,
    })?;
    let (pty, pts) = blocking::open()?;
    pty.resize(pty_process::Size::new(rows, cols))?;
    let shell = std::env::var_os("SHELL")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "/bin/sh".into());
    let child = blocking::Command::new(shell)
        .arg("-i")
        .env("TERM", "xterm")
        .spawn(pts)?;
    Ok((terminal, pty, child))
}

pub(super) fn exit_code(status: ExitStatus) -> ExitCode {
    ExitCode::from(
        status
            .code()
            .unwrap_or_else(|| 128 + status.signal().unwrap_or(0)) as u8,
    )
}

fn interact(
    child: &mut Child,
    pty: &mut Pty,
    terminal: &mut Terminal,
    mut size: (u16, u16),
) -> Result<ExitStatus> {
    let stdin = io::stdin();
    let timeout = Timespec {
        tv_sec: 0,
        tv_nsec: 200_000_000,
    };
    let mut buf = [0; 8192];
    loop {
        let mut fds = [
            PollFd::new(&stdin, PollFlags::IN),
            PollFd::new(pty, PollFlags::IN),
        ];
        match poll(&mut fds, Some(&timeout)) {
            Err(Errno::INTR) => continue,
            result => {
                result?;
            }
        }
        let input = fds[0].revents();
        let output = fds[1].revents();
        let (cols, rows) = dimensions()?;
        if (cols, rows) != size {
            pty.resize(pty_process::Size::new(rows, cols))?;
            terminal.resize(cols, rows, 0, 0)?;
            size = (cols, rows);
            draw(terminal)?;
        }
        if !output.is_empty() {
            match pty.read(&mut buf) {
                Ok(0) => return Ok(child.wait()?),
                Err(e) if e.raw_os_error() == Some(Errno::IO.raw_os_error()) => {
                    return Ok(child.wait()?);
                }
                result => terminal.vt_write(&buf[..result?]),
            }
            for event in terminal.events() {
                if let Event::PtyWrite(bytes) = event {
                    pty.write_all(&bytes)?;
                }
            }
            draw(terminal)?;
        } else if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if !input.is_empty() {
            let n = rustix::io::read(&stdin, &mut buf)?;
            if n == 0 {
                return Err("input terminal disconnected".into());
            }
            pty.write_all(&buf[..n])?;
        }
    }
}

fn draw(terminal: &Terminal) -> Result<()> {
    let options = FormatterOptions::new().with_trim(true);
    let text = Formatter::new(terminal, options)?.format_alloc()?;
    let mut frame = Vec::from(b"\x1b[?25l\x1b[H\x1b[2J".as_slice());
    for (row, line) in text.split(|&b| b == b'\n').enumerate() {
        if !line.is_empty() {
            write!(frame, "\x1b[{};1H", row + 1)?;
            frame.extend_from_slice(line);
        }
    }
    write!(
        frame,
        "\x1b[{};{}H",
        terminal.cursor_y()? + 1,
        terminal.cursor_x()? + 1
    )?;
    if terminal.is_cursor_visible()? {
        frame.extend_from_slice(b"\x1b[?25h");
    }
    let mut out = io::stdout().lock();
    out.write_all(&frame)?;
    out.flush()?;
    Ok(())
}
