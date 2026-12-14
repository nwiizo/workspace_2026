mod codex;
mod launch;
mod layout;
mod native;
mod plan;
mod tui;

use anyhow::{Context, Result, ensure};
use clap::{Args, Parser, Subcommand, ValueEnum};
use native::{Clients, field, rows};

#[derive(Parser)]
#[command(
    version,
    about = "Reopen local workspaces and coding-agent conversations in Herdr or Rex"
)]
struct Cli {
    /// Named local Herdr session (defaults to the current Herdr socket).
    #[arg(long, global = true)]
    herdr_session: Option<String>,
    /// Saved Herdr SSH machine (label or ID) to read from or create in.
    #[arg(long, global = true, conflicts_with = "herdr_session")]
    machine: Option<String>,
    /// Rex host label or server address to read from or create in.
    #[arg(long, global = true)]
    rex_server: Option<String>,
    #[command(subcommand)]
    action: Action,
}
#[derive(Clone, Copy, Hash, ValueEnum)]
enum Manager {
    Herdr,
    Rex,
}

#[derive(Subcommand)]
enum Action {
    /// List source IDs and names.
    List { manager: Manager },
    /// Open the workspace selected in the Herdr TUI in Rex.app.
    OpenInRex,
    /// Launch a Herdr workspace in a new Rex session.
    ToRex(Transfer),
    /// Launch a Rex session in a new Herdr workspace.
    ToHerdr(Transfer),
}
#[derive(Args)]
pub struct Transfer {
    /// Source workspace/session ID or name.
    source: String,
    /// Destination name (defaults to the source name).
    #[arg(long)]
    name: Option<String>,
    /// Only transfer this full Herdr pane ID or Rex block ID.
    #[arg(long)]
    pane: Option<String>,
    /// Known conversation UUID if the selected agent did not report it.
    #[arg(long, requires = "pane")]
    resume_id: Option<String>,
    /// Print the plan as JSON without creating anything.
    #[arg(long)]
    dry_run: bool,
}
impl Transfer {
    fn includes(&self, id: &str) -> bool {
        self.pane.as_deref().is_none_or(|p| p == id)
    }
}

fn entries(c: &Clients, manager: Manager) -> Result<Vec<(String, String)>> {
    let (data, key, id) = match manager {
        Manager::Herdr => (
            c.herdr(&["workspace", "list"])?,
            "workspaces",
            "workspace_id",
        ),
        Manager::Rex => (c.rex(&["ls", "--json"])?, "sessions", "session_id"),
    };
    rows(&data, key)?
        .iter()
        .map(|v| {
            Ok((
                field(v, id)?.to_owned(),
                v["label"].as_str().unwrap_or(field(v, id)?).to_owned(),
            ))
        })
        .collect()
}

fn main() -> Result<()> {
    let cli = Cli::parse();
    let c = Clients {
        herdr_session: cli.herdr_session,
        herdr_machine: cli.machine,
        rex_server: cli.rex_server,
    };
    let (req, destination, plan) = match cli.action {
        Action::OpenInRex => return tui::open(&c),
        Action::List { manager } => {
            for (id, name) in entries(&c, manager)? {
                println!("{id}\t{name}");
            }
            return Ok(());
        }
        Action::ToRex(req) => {
            let plan = plan::from_herdr(&c, &req)?;
            (req, Manager::Rex, plan)
        }
        Action::ToHerdr(req) => {
            let plan = plan::from_rex(&c, &req)?;
            (req, Manager::Herdr, plan)
        }
    };
    plan.verify(c.remote(destination).is_none())?;
    if req.dry_run {
        println!("{}", serde_json::to_string_pretty(&plan)?);
        return Ok(());
    }
    println!("{}", create_destination(&c, destination, &plan)?);
    Ok(())
}

fn create_destination(c: &Clients, destination: Manager, plan: &plan::Workspace) -> Result<String> {
    let _lock = destination_lock(destination, c.remote(destination), &plan.name)?;
    ensure!(
        !entries(c, destination)?
            .iter()
            .any(|(_, label)| label == &plan.name),
        "a destination named {:?} exists; select a different --name",
        plan.name
    );
    let mut created = None;
    let result = launch::workspace(c, destination, plan, &mut created);
    if let Err(error) = result {
        if let Some(id) = created {
            return Err(error.context(format!(
                "partial destination {id} remains; inspect it before retrying"
            )));
        }
        return Err(
            error.context("creating destination; check the destination list before retrying")
        );
    }
    created.context("destination ID missing")
}

// Both native managers allow duplicate names. Keep simultaneous transfers
// started from this machine from passing the name check together. The lock
// is per destination server, and the OS releases it on exit.
fn destination_lock(manager: Manager, remote: Option<&str>, name: &str) -> Result<std::fs::File> {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut key = DefaultHasher::new();
    (manager, remote, name).hash(&mut key);
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(state_dir()?.join(format!("{:016x}.lock", key.finish())))?;
    lock.try_lock()
        .with_context(|| format!("could not lock destination {name:?} for transfer"))?;
    Ok(lock)
}

fn state_dir() -> Result<std::path::PathBuf> {
    use std::{env, fs, path::PathBuf};
    let state = env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .context("no local state directory")?
        .join("herdr-rex");
    fs::create_dir_all(&state)?;
    Ok(state)
}
