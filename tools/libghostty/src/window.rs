use std::cell::Cell;
use std::io::{ErrorKind, Read, Write};
use std::process::{Child, ExitCode};
use std::rc::Rc;
use std::time::Duration;

use eframe::egui::{self, Color32, Event, FontId, Key, Rect, Vec2};
use ghostty_vt::render::{CellIterator, RowIterator};
use ghostty_vt::{RenderState, Terminal, key, paste, terminal::Mode};
use pty_process::blocking::Pty;
use rustix::fs::{OFlags, fcntl_getfl, fcntl_setfl};

use crate::{Result, shell};

pub(super) fn run() -> Result<ExitCode> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([840.0, 512.0])
            .with_min_inner_size([260.0, 140.0]),
        ..Default::default()
    };
    let status = Rc::new(Cell::new(ExitCode::SUCCESS));
    let app_status = Rc::clone(&status);
    eframe::run_native(
        "libghostty-vt",
        options,
        Box::new(move |cc| {
            // A hidden macOS window may not receive the first redraw event.
            if let Some(window) = cc.winit_window() {
                window.set_visible(true);
                window.request_redraw();
            }
            Window::new(app_status)
                .map(|window| Box::new(window) as Box<dyn eframe::App>)
                .map_err(|err| err.to_string().into())
        }),
    )?;
    Ok(status.get())
}

struct Window {
    terminal: Terminal,
    pty: Pty,
    child: Child,
    render: RenderState,
    encoder: key::Encoder,
    pending: Vec<u8>,
    preedit: String,
    status: Rc<Cell<ExitCode>>,
}

impl Window {
    fn new(status: Rc<Cell<ExitCode>>) -> Result<Self> {
        let render = RenderState::new()?;
        let encoder = key::Encoder::new()?;
        let (terminal, pty, child) = shell::spawn(80, 24)?;
        let window = Self {
            terminal,
            pty,
            child,
            render,
            encoder,
            pending: Vec::new(),
            preedit: String::new(),
            status,
        };
        fcntl_setfl(&window.pty, fcntl_getfl(&window.pty)? | OFlags::NONBLOCK)?;
        Ok(window)
    }

    fn update_screen(&mut self, ui: &mut egui::Ui) -> Result<()> {
        if let Some(status) = self.child.try_wait()? {
            self.status.set(shell::exit_code(status));
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
            return Ok(());
        }
        let font = FontId::monospace(16.0);
        let cell = ui
            .ctx()
            .fonts_mut(|f| egui::vec2(f.glyph_width(&font, 'M'), f.row_height(&font).ceil()));
        let area = ui.max_rect().shrink(10.0);
        let cols = (area.width() / cell.x).max(1.0) as u16;
        let rows = (area.height() / cell.y).max(1.0) as u16;
        if (cols, rows) != (self.terminal.cols()?, self.terminal.rows()?) {
            self.terminal
                .resize(cols, rows, cell.x as u32, cell.y as u32)?;
            self.pty.resize(pty_process::Size::new(rows, cols))?;
        }

        // Bound work per frame so continuous shell output cannot starve key events.
        let mut buf = [0; 8192];
        for _ in 0..16 {
            match self.pty.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => self.terminal.vt_write(&buf[..n]),
                Err(e)
                    if e.kind() == ErrorKind::WouldBlock
                        || e.raw_os_error() == Some(rustix::io::Errno::IO.raw_os_error()) =>
                {
                    break;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => continue,
                Err(e) => return Err(e.into()),
            }
        }
        for event in self.terminal.events() {
            if let ghostty_vt::Event::PtyWrite(reply) = event {
                self.pending.extend(reply);
            }
        }
        for event in ui.ctx().input(|i| i.events.clone()) {
            self.input(event)?;
        }
        if !self.pending.is_empty() {
            match self.pty.write(&self.pending) {
                Ok(n) => {
                    self.pending.drain(..n);
                }
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {}
                Err(e) => return Err(e.into()),
            }
        }
        self.draw(ui, area, cell, font)?;
        ui.ctx().request_repaint_after(Duration::from_millis(40));
        Ok(())
    }

    fn input(&mut self, event: Event) -> Result<()> {
        match event {
            Event::Text(text) => self.pending.extend(text.bytes()),
            Event::Ime(egui::ImeEvent::Preedit { text, .. }) => self.preedit = text,
            Event::Ime(egui::ImeEvent::Commit(text)) => {
                self.preedit.clear();
                self.pending.extend(text.bytes());
            }
            Event::Paste(text) => {
                let mut data = text.into_bytes();
                let mut encoded = vec![0; data.len() + 12];
                let n = paste::encode(
                    &mut data,
                    self.terminal.mode(Mode::BRACKETED_PASTE)?,
                    &mut encoded,
                )?;
                self.pending.extend_from_slice(&encoded[..n]);
            }
            Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } if !modifiers.mac_cmd => {
                let name = key.name().as_bytes();
                if modifiers.ctrl && name.len() == 1 && name[0].is_ascii_alphabetic() {
                    self.pending.push(name[0].to_ascii_uppercase() - b'@');
                    return Ok(());
                }
                let key = match key {
                    Key::Enter => key::Key::Enter,
                    Key::Tab => key::Key::Tab,
                    Key::Backspace => key::Key::Backspace,
                    Key::Escape => key::Key::Escape,
                    Key::ArrowUp => key::Key::ArrowUp,
                    Key::ArrowDown => key::Key::ArrowDown,
                    Key::ArrowLeft => key::Key::ArrowLeft,
                    Key::ArrowRight => key::Key::ArrowRight,
                    Key::Home => key::Key::Home,
                    Key::End => key::Key::End,
                    Key::Delete => key::Key::Delete,
                    Key::PageDown => key::Key::PageDown,
                    Key::PageUp => key::Key::PageUp,
                    _ => return Ok(()),
                };
                let mut mods = key::Mods::empty();
                mods.set(key::Mods::SHIFT, modifiers.shift);
                mods.set(key::Mods::CTRL, modifiers.ctrl);
                mods.set(key::Mods::ALT, modifiers.alt);
                let mut event = key::Event::new()?;
                event
                    .set_action(key::Action::Press)
                    .set_key(key)
                    .set_mods(mods);
                self.encoder
                    .set_options_from_terminal(&self.terminal)
                    .encode_to_vec(&event, &mut self.pending)?;
            }
            _ => {}
        }
        Ok(())
    }

    fn draw(&mut self, ui: &egui::Ui, area: Rect, cell: Vec2, font: FontId) -> Result<()> {
        let painter = ui.painter();
        painter.rect_filled(ui.max_rect(), 0, Color32::from_rgb(23, 25, 28));
        let snapshot = self.render.update(&self.terminal)?;
        let mut rows = RowIterator::new()?;
        let mut cells = CellIterator::new()?;
        let mut rows = rows.update(&snapshot)?;
        let mut y = area.top();
        let mut text = String::new();
        while let Some(row) = rows.next() {
            let mut cells = cells.update(row)?;
            let mut x = area.left();
            while let Some(c) = cells.next() {
                let pos = egui::pos2(x, y);
                if let Some(bg) = c.bg_color()? {
                    painter.rect_filled(
                        Rect::from_min_size(pos, cell),
                        0,
                        Color32::from_rgb(bg.r, bg.g, bg.b),
                    );
                }
                text.clear();
                c.graphemes_utf8(&mut text)?;
                if !text.is_empty() {
                    let fg = c
                        .fg_color()?
                        .map_or(Color32::LIGHT_GRAY, |v| Color32::from_rgb(v.r, v.g, v.b));
                    painter.text(pos, egui::Align2::LEFT_TOP, &text, font.clone(), fg);
                }
                x += cell.x;
            }
            y += cell.y;
        }
        if let Some(cursor) = snapshot.cursor_viewport()? {
            let pos = area.min + egui::vec2(cursor.x as f32 * cell.x, cursor.y as f32 * cell.y);
            let caret = Rect::from_min_size(pos, egui::vec2(2.0, cell.y));
            if snapshot.cursor_visible()? {
                painter.rect_filled(caret, 0, Color32::WHITE);
            }
            painter.text(
                pos,
                egui::Align2::LEFT_TOP,
                &self.preedit,
                font,
                Color32::WHITE,
            );
            ui.ctx().output_mut(|o| {
                o.ime = Some(egui::output::IMEOutput {
                    purpose: egui::IMEPurpose::Normal,
                    rect: area,
                    cursor_rect: caret,
                    should_interrupt_composition: false,
                })
            });
        }
        Ok(())
    }
}

impl eframe::App for Window {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        if let Err(error) = self.update_screen(ui) {
            eprintln!("libghostty-vt: {error}");
            self.status.set(ExitCode::FAILURE);
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}
