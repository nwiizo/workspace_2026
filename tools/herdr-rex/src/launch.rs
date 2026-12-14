use crate::{
    Manager,
    native::{Clients, field},
    plan::{Direction, Pane, Split, Workspace},
};
use anyhow::{Context, Result};

pub fn workspace(
    c: &Clients,
    dest: Manager,
    plan: &Workspace,
    created: &mut Option<String>,
) -> Result<()> {
    for tab in &plan.tabs {
        let mut blocks: Vec<String> = Vec::new();
        for pane in &tab.panes {
            if let Some(agent) = &pane.agent
                && agent.session_id.is_none()
            {
                eprintln!(
                    "{}: starting a new {} conversation (no session ID found)",
                    pane.source, agent.program
                );
            }
            let anchor = match &pane.split {
                Some(split) => Some((
                    blocks
                        .get(split.anchor)
                        .context("split anchor is not an earlier pane")?
                        .as_str(),
                    split,
                )),
                None => None,
            };
            let block = match dest {
                Manager::Rex => rex(c, &plan.name, &tab.label, pane, created, anchor),
                Manager::Herdr => herdr(c, &plan.name, &tab.label, pane, created, anchor),
            }
            .with_context(|| {
                format!("opening source pane {} in tab {:?}", pane.source, tab.label)
            })?;
            blocks.push(block);
        }
    }
    Ok(())
}

fn rex(
    c: &Clients,
    name: &str,
    tab: &str,
    p: &Pane,
    created: &mut Option<String>,
    anchor: Option<(&str, &Split)>,
) -> Result<String> {
    let first = created.is_none();
    let ratio = anchor
        .and_then(|(_, split)| split.percent)
        .map(|percent| format!("--ratio={percent}"));
    let mut args = match (created.as_deref(), anchor) {
        (None, _) => vec!["new", name, "--window", tab],
        (Some(s), None) => vec!["window", "new", "-s", s, tab, "--focus=false"],
        (Some(s), Some((b, split))) => {
            let direction = match split.direction {
                Direction::Right => "--split=right",
                Direction::Down => "--split=below",
            };
            vec!["split", "-s", s, "-b", b, direction, "--focus=false"]
        }
    };
    args.extend(ratio.as_deref());
    args.extend(["--json", "--cwd", &p.cwd]);
    if let Some(agent) = &p.agent {
        args.extend(["--keep-open", "--", &agent.program]);
        if let Some(id) = &agent.session_id {
            args.extend([agent.verb(), id]);
        }
    }
    let v = c.rex(&args)?;
    let w = if first {
        *created = Some(field(&v, "session_id")?.into());
        &v["initial_windows"][0]
    } else {
        &v
    };
    Ok(w["block_ids"][0]
        .as_str()
        .context("missing new Rex block ID")?
        .into())
}

fn herdr(
    c: &Clients,
    name: &str,
    tab: &str,
    p: &Pane,
    created: &mut Option<String>,
    anchor: Option<(&str, &Split)>,
) -> Result<String> {
    let first = created.is_none();
    // nwiizo-coding-style: only Rex sources reach Herdr and they carry no
    // ratio; pass --ratio after checking Herdr's ratio semantics if one does.
    let mut args = match (created.as_deref(), anchor) {
        (None, _) => vec!["workspace", "create", "--label", name],
        (Some(s), None) => vec!["tab", "create", "--workspace", s, "--label", tab],
        (Some(_), Some((b, split))) => {
            let direction = match split.direction {
                Direction::Right => "right",
                Direction::Down => "down",
            };
            vec!["pane", "split", "--pane", b, "--direction", direction]
        }
    };
    args.extend(["--cwd", &p.cwd, "--no-focus"]);
    if let Some(env) = p.config_dir.as_deref() {
        args.extend(["--env", env]);
    }
    let v = c.herdr(&args)?;
    if first {
        *created = Some(field(&v["workspace"], "workspace_id")?.into());
        c.herdr_action(&["tab", "rename", field(&v["tab"], "tab_id")?, tab])?;
    }
    let pane = if anchor.is_some() {
        &v["pane"]
    } else {
        &v["root_pane"]
    };
    let id = field(pane, "pane_id")?;
    if let Some(agent) = &p.agent {
        let label = format!("{}-{}", agent.program, id.replace(':', "-").to_lowercase());
        let mut args = vec![
            "agent",
            "start",
            &label,
            "--kind",
            &agent.program,
            "--pane",
            id,
        ];
        if let Some(session_id) = &agent.session_id {
            args.extend(["--", agent.verb(), session_id]);
        }
        c.herdr_action(&args)?;
    }
    Ok(id.into())
}
