use crate::{
    Transfer, codex, layout,
    native::{Clients, field, rows},
};
use anyhow::{Context, Result, bail, ensure};
use serde::Serialize;
use serde_json::Value;
use std::path::Path;
use uuid::Uuid;

#[derive(Serialize)]
pub struct Workspace {
    pub name: String,
    pub tabs: Vec<Tab>,
}
#[derive(Serialize)]
pub struct Tab {
    pub label: String,
    /// In creation order: the first pane fills the tab, and each later pane
    /// splits an earlier one.
    pub panes: Vec<Pane>,
}
#[derive(Serialize)]
pub struct Pane {
    pub source: String,
    pub cwd: String,
    pub agent: Option<Agent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub split: Option<Split>,
    #[serde(skip)]
    pub config_dir: Option<String>,
}

#[derive(Serialize, Clone, Copy)]
pub struct Split {
    /// Index of the earlier pane in this tab whose block is divided.
    pub anchor: usize,
    pub direction: Direction,
    /// The new pane's share of the divided block; None keeps the destination's default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub percent: Option<u8>,
}
#[derive(Serialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Right,
    Down,
}

impl Split {
    /// The previous pane split to the right, for sources without a layout.
    fn after(index: usize) -> Option<Self> {
        (index > 0).then(|| Self {
            anchor: index - 1,
            direction: Direction::Right,
            percent: None,
        })
    }
}

#[derive(Serialize)]
pub struct Agent {
    pub program: String,
    /// None starts a new conversation.
    pub session_id: Option<String>,
}
impl Agent {
    fn new(program: &str, id: Option<&str>) -> Result<Self> {
        ensure!(
            matches!(program, "codex" | "claude"),
            "unsupported agent {program}"
        );
        let id = id
            .map(Uuid::parse_str)
            .transpose()
            .context("invalid agent conversation UUID")?;
        Ok(Self {
            program: program.into(),
            session_id: id.map(|id| id.to_string()),
        })
    }
    pub fn verb(&self) -> &str {
        if self.program == "codex" {
            "resume"
        } else {
            "--resume"
        }
    }
}

impl Workspace {
    /// A remote destination resolves directories on its own machine, so only
    /// a local destination is checked against this machine's filesystem.
    pub fn verify(&self, local_destination: bool) -> Result<()> {
        ensure!(!self.tabs.is_empty(), "no matching terminal panes");
        for name in std::iter::once(&self.name).chain(self.tabs.iter().map(|t| &t.label)) {
            ensure!(
                !name.is_empty() && !name.starts_with('-') && !name.chars().any(char::is_control),
                "invalid destination label {name:?}"
            );
        }
        for pane in self.tabs.iter().flat_map(|t| &t.panes) {
            let cwd = Path::new(&pane.cwd);
            ensure!(
                cwd.is_absolute(),
                "pane {}: working directory is not absolute: {}",
                pane.source,
                pane.cwd
            );
            ensure!(
                !local_destination || cwd.is_dir(),
                "pane {}: local directory unavailable: {}",
                pane.source,
                pane.cwd
            );
        }
        Ok(())
    }
}

pub fn from_herdr(c: &Clients, req: &Transfer) -> Result<Workspace> {
    let response = c.herdr(&["api", "snapshot"])?;
    let s = &response["snapshot"];
    let mut matches = rows(s, "workspaces")?
        .iter()
        .filter(|w| w["workspace_id"] == req.source || w["label"] == req.source);
    let ws = matches.next().context("Herdr workspace not found")?;
    ensure!(
        matches.next().is_none(),
        "ambiguous Herdr name; use the workspace ID"
    );
    let mut tabs = Vec::new();
    // Codex records are read from this machine, so a remote Herdr keeps only
    // the IDs it reported itself.
    let mut codex_sessions = None;
    for tab in rows(s, "tabs")?
        .iter()
        .filter(|t| t["workspace_id"] == ws["workspace_id"])
    {
        let mut panes = Vec::new();
        for p in rows(s, "panes")?
            .iter()
            .filter(|p| p["tab_id"] == tab["tab_id"])
        {
            let id = field(p, "pane_id")?;
            if !req.includes(id) {
                continue;
            }
            let mut agent =
                herdr_agent(p, req.resume_id.as_deref()).with_context(|| format!("pane {id}"))?;
            let cwd = p["foreground_cwd"]
                .as_str()
                .or(p["cwd"].as_str())
                .context("missing Herdr cwd")?;
            if let Some(agent) = agent.as_mut().filter(|a| {
                a.program == "codex" && a.session_id.is_none() && c.herdr_machine.is_none()
            }) {
                let title = p["terminal_title_stripped"]
                    .as_str()
                    .or(p["terminal_title"].as_str())
                    .unwrap_or_default();
                if codex_sessions.is_none() {
                    codex_sessions = Some(codex::Sessions::load()?);
                }
                if let Some(sessions) = &codex_sessions {
                    agent.session_id = sessions
                        .find(title, cwd)
                        .with_context(|| format!("pane {id}: finding its Codex conversation"))?;
                }
            }
            panes.push(Pane {
                source: id.into(),
                cwd: cwd.into(),
                agent,
                split: None,
                config_dir: None,
            });
        }
        let label = field(tab, "label")?;
        if panes.len() > 1 {
            panes = arrange(c, panes).with_context(|| format!("arranging Herdr tab {label:?}"))?;
        }
        if !panes.is_empty() {
            tabs.push(Tab {
                label: label.into(),
                panes,
            });
        }
    }
    Ok(Workspace {
        name: req
            .name
            .clone()
            .unwrap_or_else(|| ws["label"].as_str().unwrap_or(&req.source).into()),
        tabs,
    })
}

/// Order a tab's panes by Herdr's split layout. Panes outside the layout,
/// such as floating ones, follow it split to the right.
fn arrange(c: &Clients, mut panes: Vec<Pane>) -> Result<Vec<Pane>> {
    let first = panes.first().context("empty tab")?;
    let layout = c.herdr(&["pane", "layout", "--pane", &first.source])?;
    let mut ordered: Vec<Pane> = Vec::new();
    for (id, split) in layout::order(&layout["layout"])? {
        let i = (panes.iter())
            .position(|p| p.source == id)
            .with_context(|| format!("layout names unknown pane {id}"))?;
        let mut pane = panes.remove(i);
        pane.split = split;
        ordered.push(pane);
    }
    for mut pane in panes {
        pane.split = Split::after(ordered.len());
        ordered.push(pane);
    }
    Ok(ordered)
}

fn herdr_agent(p: &Value, override_id: Option<&str>) -> Result<Option<Agent>> {
    let session = &p["agent_session"];
    let Some(agent) = p["agent"].as_str().or(session["agent"].as_str()) else {
        ensure!(
            override_id.is_none(),
            "cannot apply --resume-id to an unidentified agent"
        );
        return Ok(None);
    };
    let id = override_id.or_else(|| {
        (session["agent"] == agent && session["kind"] == "id")
            .then(|| session["value"].as_str())
            .flatten()
    });
    Ok(Some(Agent::new(agent, id)?))
}

pub fn from_rex(c: &Clients, req: &Transfer) -> Result<Workspace> {
    ensure!(!req.source.starts_with('-'), "invalid session selector");
    let ws = c.rex(&["session", "inspect", &req.source, "--json"])?;
    let mut tabs = Vec::new();
    for win in rows(&ws, "windows")? {
        let mut panes = Vec::new();
        for layer in rows(win, "layers")? {
            for block in rows(layer, "blocks")? {
                let id = field(block, "block_id")?;
                if !req.includes(id) {
                    continue;
                }
                ensure!(
                    block["creator_name"] == "com.superlogical.terminal",
                    "unsupported Rex block {id}; select a terminal with --pane"
                );
                let mut pane = rex_pane(c, id, req.resume_id.as_deref())
                    .with_context(|| format!("block {id}"))?;
                pane.split = Split::after(panes.len());
                panes.push(pane);
            }
        }
        if !panes.is_empty() {
            tabs.push(Tab {
                label: field(win, "label")?.into(),
                panes,
            });
        }
    }
    Ok(Workspace {
        name: req.name.clone().unwrap_or(field(&ws, "label")?.into()),
        tabs,
    })
}

fn rex_pane(c: &Clients, id: &str, override_id: Option<&str>) -> Result<Pane> {
    let call = |method| c.rex(&["block", "call", "-b", id, method, "{}"]);
    let records = call("program_resume_records")?;
    let records = rows(&records, "records")?;
    let record = records.iter().find(|r| r["chosen"] == true);
    // A newly allocated Rex terminal can be visible before its shell starts.
    let mut process = call("process")?;
    for _ in 0..10 {
        if record.and_then(|r| r["cwd"].as_str()).is_some()
            || process["foreground"]["cwd"].is_string()
            || process["child"]["cwd"].is_string()
        {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
        process = call("process")?;
    }
    let foreground = &process["foreground"];
    let name = foreground["name"].as_str().unwrap_or("");
    let cwd = record
        .and_then(|r| r["cwd"].as_str())
        .or(foreground["cwd"].as_str())
        .or(process["child"]["cwd"].as_str())
        .context("missing Rex working directory")?;
    let mut config_dir = None;
    let agent = if let Some(r) = record {
        ensure!(
            r["trusted"] == true,
            "Rex has not approved this resume record"
        );
        let program = field(r, "program")?;
        let cmd = rows(r, "command")?;
        let verb = match program {
            "codex" => "resume",
            "claude" => "--resume",
            _ => bail!("unsupported Rex program {program}"),
        };
        let detected = cmd
            .windows(2)
            .find(|pair| pair[0] == verb)
            .and_then(|pair| pair[1].as_str());
        let id = override_id.or(detected);
        let key = if program == "claude" {
            "CLAUDE_CONFIG_DIR="
        } else {
            "CODEX_HOME="
        };
        config_dir = r["env"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .find(|v| v.starts_with(key))
            .map(str::to_owned);
        Some(Agent::new(program, id)?)
    } else {
        let status = call("program_status")?;
        let reported = rows(&status, "records")?.iter().find_map(|s| {
            s["effective_app"]
                .as_str()
                .or(s["app"].as_str())
                .filter(|s| matches!(*s, "codex" | "claude"))
        });
        let recognized = matches!(name, "codex" | "claude")
            .then_some(name)
            .or(reported)
            .or_else(|| {
                records.iter().find_map(|r| {
                    r["program"]
                        .as_str()
                        .filter(|s| matches!(*s, "codex" | "claude"))
                })
            });
        match (recognized, override_id) {
            (Some(program), id) => Some(Agent::new(program, id)?),
            (None, Some(_)) => bail!("cannot apply --resume-id to an unidentified agent"),
            (None, None) => None,
        }
    };
    Ok(Pane {
        source: id.into(),
        cwd: cwd.into(),
        agent,
        split: None,
        config_dir,
    })
}
