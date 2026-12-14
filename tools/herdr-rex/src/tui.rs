use crate::{Clients, Manager, Transfer, create_destination, entries, plan, state_dir};
use anyhow::{Context, Result, ensure};
use std::{
    env,
    fs::OpenOptions,
    hash::{DefaultHasher, Hash, Hasher},
    io::{Read, Seek, Write},
    process::Command,
};

pub fn open(c: &Clients) -> Result<()> {
    ensure!(
        c.herdr_machine.is_none() && c.rex_server.is_none(),
        "open-in-rex follows the local Herdr TUI and Rex.app; use to-rex with --machine or --rex-server"
    );
    let source = env::var("HERDR_ACTIVE_WORKSPACE_ID")
        .context("use the Open in Rex shortcut inside the Herdr TUI")?;
    let socket = env::var_os("HERDR_SOCKET_PATH").context("Herdr did not supply its socket")?;
    let mut key = DefaultHasher::new();
    (socket, &source).hash(&mut key);
    let mut link = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(state_dir()?.join(format!("herdr-{:016x}.session", key.finish())))?;
    link.try_lock()
        .context("already opening this workspace in Rex")?;
    let mut saved = String::new();
    link.read_to_string(&mut saved)?;
    let sessions = entries(c, Manager::Rex)?;
    if sessions.iter().any(|(id, _)| id == &saved) {
        return show(&saved);
    }
    let req = Transfer {
        source,
        name: None,
        pane: None,
        resume_id: None,
        dry_run: false,
    };
    let mut plan = plan::from_herdr(c, &req)?;
    // A same-named Rex session can belong to a different project.
    let base = plan.name.clone();
    for n in 1.. {
        if sessions.iter().all(|(_, name)| name != &plan.name) {
            break;
        }
        plan.name = format!("{base} (Herdr {n})");
    }
    plan.verify(true)?;
    let id = create_destination(c, Manager::Rex, &plan)?;
    // Save before showing so a denied macOS automation request can be retried.
    link.rewind()?;
    link.set_len(0)?;
    link.write_all(id.as_bytes())
        .with_context(|| format!("remembering Rex session {id}"))?;
    link.sync_data()?;
    show(&id)
}

fn show(id: &str) -> Result<()> {
    let result = Command::new("osascript")
        .args(["-e", include_str!("show.applescript"), id])
        .output()
        .context("opening Rex.app through macOS automation")?;
    ensure!(
        result.status.success(),
        "could not show Rex session {id}: {}",
        String::from_utf8_lossy(&result.stderr).trim()
    );
    Ok(())
}
