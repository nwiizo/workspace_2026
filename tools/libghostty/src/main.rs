mod shell;
mod window;

use std::io::{self, Write};
use std::process::ExitCode;

use ghostty_vt::fmt::{Format, Formatter, FormatterOptions};
use ghostty_vt::{Terminal, TerminalOptions};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> Result<ExitCode> {
    let mut args = std::env::args_os().skip(1);
    match (args.next(), args.next()) {
        (None, None) => window::run(),
        (Some(arg), None) if arg == "--tty" => shell::run(),
        (Some(arg), None) if arg == "--demo" => {
            demo()?;
            Ok(ExitCode::SUCCESS)
        }
        _ => Err("usage: libghostty-vt-demo [--tty | --demo]".into()),
    }
}

fn demo() -> Result<()> {
    let mut terminal = Terminal::new(TerminalOptions {
        cols: 32,
        rows: 2,
        max_scrollback: 0,
    })?;
    terminal.vt_write(b"Hello from Rust!\r\nDownloading...");
    // Return to the start of the second line and erase its previous contents.
    terminal.vt_write(b"\r\x1b[KReady");

    let options = FormatterOptions::new()
        .with_format(Format::Plain)
        .with_trim(true);
    let mut stdout = io::stdout().lock();
    Formatter::new(&terminal, options)?.format_to(&mut stdout)?;
    writeln!(stdout)?;
    Ok(())
}
