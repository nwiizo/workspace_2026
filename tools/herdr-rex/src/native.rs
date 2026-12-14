use crate::Manager;
use anyhow::{Context, Result, bail};
use serde_json::Value;
use std::{env, path::Path, process::Command};

const BUNDLED_REX: &str =
    "/Applications/Rex.app/Contents/Helpers/Rex Server.rex/Contents/MacOS/rex";

pub struct Clients {
    pub herdr_session: Option<String>,
    pub herdr_machine: Option<String>,
    pub rex_server: Option<String>,
}

impl Clients {
    /// The remote machine or server a manager's commands go to, if any.
    pub fn remote(&self, manager: Manager) -> Option<&str> {
        match manager {
            Manager::Herdr => self.herdr_machine.as_deref(),
            Manager::Rex => self.rex_server.as_deref(),
        }
    }

    pub fn rex(&self, args: &[&str]) -> Result<Value> {
        let mut cmd = Command::new(env::var_os("REX_BIN").unwrap_or_else(|| {
            if cfg!(target_os = "macos")
                && Path::new(BUNDLED_REX).is_file()
                && !env::split_paths(&env::var_os("PATH").unwrap_or_default())
                    .any(|p| p.join("rex").is_file())
            {
                BUNDLED_REX.into()
            } else {
                "rex".into()
            }
        }));
        if let Some(server) = &self.rex_server {
            cmd.args(["-S", server]);
        }
        json(&mut cmd, args)
    }

    fn herdr_command(&self) -> Command {
        let mut cmd = Command::new("herdr");
        if let Some(session) = &self.herdr_session {
            cmd.args(["--session", session]);
        }
        if let Some(machine) = &self.herdr_machine {
            cmd.args(["--machine", machine]);
        }
        cmd
    }

    pub fn herdr_action(&self, args: &[&str]) -> Result<()> {
        run(&mut self.herdr_command(), args)?;
        Ok(())
    }

    pub fn herdr(&self, args: &[&str]) -> Result<Value> {
        let result = json(&mut self.herdr_command(), args)?;
        result
            .get("result")
            .cloned()
            .context("Herdr response is missing result")
    }
}

fn json(cmd: &mut Command, args: &[&str]) -> Result<Value> {
    serde_json::from_slice(&run(cmd, args)?)
        .with_context(|| format!("invalid JSON for {}", args[0]))
}

fn run(cmd: &mut Command, args: &[&str]) -> Result<Vec<u8>> {
    let op = format!("{} {}", cmd.get_program().to_string_lossy(), args[0]);
    let output = cmd
        .args(args)
        .output()
        .with_context(|| format!("starting {op}"))?;
    if !output.status.success() {
        bail!(
            "{op} failed ({}): {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

pub fn field<'a>(v: &'a Value, key: &str) -> Result<&'a str> {
    v[key]
        .as_str()
        .with_context(|| format!("missing text field {key}"))
}

pub fn rows<'a>(v: &'a Value, key: &str) -> Result<&'a [Value]> {
    v[key]
        .as_array()
        .map(Vec::as_slice)
        .with_context(|| format!("missing list {key}"))
}
