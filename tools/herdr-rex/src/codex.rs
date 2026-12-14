//! Find the Codex conversation a Herdr pane shows when Herdr reported no ID.
//!
//! Codex titles its terminal "<thread name> | <project>". Its home keeps
//! `session_index.jsonl` (thread names) and `sessions/**/rollout-*-<id>.jsonl`
//! whose first line records the conversation's working directory.
use anyhow::{Context, Result};
use serde_json::Value;
use std::{
    collections::HashMap,
    env, fs,
    io::{self, BufRead, BufReader},
    path::{Path, PathBuf},
};

pub struct Sessions {
    /// Conversation ID to its current thread name and last update time.
    index: HashMap<String, (String, String)>,
    rollouts: HashMap<String, PathBuf>,
}

impl Sessions {
    pub fn load() -> Result<Self> {
        let home = env::var_os("CODEX_HOME")
            .map(PathBuf::from)
            .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".codex")))
            .context("no Codex home")?;
        Self::load_from(&home)
    }

    fn load_from(home: &Path) -> Result<Self> {
        let text = match fs::read_to_string(home.join("session_index.jsonl")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            read => read.context("reading Codex session index")?,
        };
        let mut index = HashMap::new();
        // Codex appends a line per rename, so a later line replaces an earlier one.
        // A line Codex is still writing does not parse and is skipped.
        for v in text
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        {
            if let (Some(id), Some(name)) = (v["id"].as_str(), v["thread_name"].as_str()) {
                let updated = v["updated_at"].as_str().unwrap_or_default();
                index.insert(id.to_owned(), (name.to_owned(), updated.to_owned()));
            }
        }
        Ok(Self {
            index,
            rollouts: rollouts(&home.join("sessions"))?,
        })
    }

    /// The conversation whose thread name is in `title` and that started in
    /// `cwd`. Several such conversations resolve to the most recently updated.
    pub fn find(&self, title: &str, cwd: &str) -> Result<Option<String>> {
        let Some((thread, _project)) = title.rsplit_once(" | ") else {
            return Ok(None);
        };
        let mut matched = Vec::new();
        for (id, (name, updated)) in &self.index {
            let Some(path) = self.rollouts.get(id).filter(|_| name == thread) else {
                continue;
            };
            if session_cwd(path)?.as_deref() == Some(cwd) {
                matched.push((updated, id));
            }
        }
        matched.sort();
        if matched.len() > 1 {
            eprintln!(
                "{} Codex conversations are named {thread:?} in {cwd}; resuming the most recently updated",
                matched.len()
            );
        }
        Ok(matched.pop().map(|(_, id)| id.clone()))
    }
}

fn rollouts(root: &Path) -> Result<HashMap<String, PathBuf>> {
    let mut found = HashMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let entries = match fs::read_dir(&dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            read => read.with_context(|| format!("reading {}", dir.display()))?,
        };
        for entry in entries {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let id = path
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|n| n.starts_with("rollout-"))
                .and_then(|n| n.strip_suffix(".jsonl"))
                .and_then(|n| n.get(n.len().saturating_sub(36)..));
            if let Some(id) = id {
                found.insert(id.to_owned(), path);
            }
        }
    }
    Ok(found)
}

fn session_cwd(path: &Path) -> Result<Option<String>> {
    let mut first = String::new();
    BufReader::new(fs::File::open(path).with_context(|| format!("opening {}", path.display()))?)
        .read_line(&mut first)?;
    let meta = serde_json::from_str::<Value>(&first).unwrap_or_default();
    Ok(meta["payload"]["cwd"].as_str().map(str::to_owned))
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "11111111-1111-4111-8111-111111111111";
    const B: &str = "22222222-2222-4222-8222-222222222222";
    const C: &str = "33333333-3333-4333-8333-333333333333";

    fn home(index: &[(&str, &str, &str)], sessions: &[(&str, &str)]) -> tempfile::TempDir {
        let home = tempfile::tempdir().unwrap();
        let day = home.path().join("sessions/2026/12/01");
        fs::create_dir_all(&day).unwrap();
        let lines: Vec<String> = index
            .iter()
            .map(|(id, name, at)| {
                serde_json::json!({"id": id, "thread_name": name, "updated_at": at}).to_string()
            })
            .collect();
        fs::write(home.path().join("session_index.jsonl"), lines.join("\n")).unwrap();
        for (id, cwd) in sessions {
            let meta =
                serde_json::json!({"type": "session_meta", "payload": {"id": id, "cwd": cwd}});
            fs::write(
                day.join(format!("rollout-2026-12-01T00-00-00-{id}.jsonl")),
                format!("{meta}\n{{}}\n"),
            )
            .unwrap();
        }
        home
    }

    fn find(home: &tempfile::TempDir, title: &str, cwd: &str) -> Option<String> {
        Sessions::load_from(home.path())
            .unwrap()
            .find(title, cwd)
            .unwrap()
    }

    #[test]
    fn matches_the_thread_name_in_the_pane_directory() {
        let h = home(
            &[(A, "Write", "2026-12-01"), (B, "Write", "2026-12-02")],
            &[(A, "/p"), (B, "/other")],
        );
        assert_eq!(find(&h, "Write | p", "/p").as_deref(), Some(A));
    }

    #[test]
    fn the_latest_rename_and_update_win() {
        let h = home(
            &[
                (A, "Old", "2026-12-01"),
                (A, "Write", "2026-12-01"),
                (B, "Write", "2026-12-03"),
                (C, "Write", "2026-12-02"),
            ],
            &[(A, "/p"), (B, "/p"), (C, "/p")],
        );
        assert_eq!(find(&h, "Write | p", "/p").as_deref(), Some(B));
        assert_eq!(find(&h, "Old | p", "/p"), None);
    }

    #[test]
    fn an_unmatched_or_untitled_pane_has_no_conversation() {
        let h = home(&[(A, "Write", "2026-12-01")], &[(A, "/p")]);
        assert_eq!(find(&h, "Other | p", "/p"), None);
        assert_eq!(find(&h, "Write", "/p"), None);
        let empty = tempfile::tempdir().unwrap();
        assert_eq!(find(&empty, "Write | p", "/p"), None);
    }
}
