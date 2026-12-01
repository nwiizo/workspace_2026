use std::io::{self, Write};

use ghostty_vt::fmt::{Format, Formatter, FormatterOptions};
use ghostty_vt::{Terminal, TerminalOptions};

fn main() -> Result<(), Box<dyn std::error::Error>> {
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
