use std::process::Command;
use std::{env, os::unix::fs::symlink, path::Path};
use tempfile::tempdir;

#[test]
fn tui_opens_the_same_destination_on_repeated_presses() {
    let dir = tempdir().unwrap();
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/manager.sh");
    for tool in ["herdr", "rex", "osascript"] {
        symlink(&fixture, dir.path().join(tool)).unwrap();
    }
    let path = env::join_paths([dir.path(), Path::new("/bin"), Path::new("/usr/bin")]).unwrap();
    for _ in 0..2 {
        let output = Command::new(env!("CARGO_BIN_EXE_herdr-rex"))
            .env_clear()
            .env("PATH", &path)
            .env("HOME", dir.path())
            .env("HERDR_ACTIVE_WORKSPACE_ID", "w1")
            .env("HERDR_SOCKET_PATH", dir.path().join("test.sock"))
            .env("FIXTURE_TUI", "1")
            .arg("open-in-rex")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    assert_eq!(
        std::fs::read_to_string(dir.path().join("opened")).unwrap(),
        "s2\ns2\n"
    );
    assert_eq!(
        std::fs::read_to_string(dir.path().join("created")).unwrap(),
        "new\n"
    );
}

#[test]
fn documents_both_transfer_directions() {
    let output = Command::new(env!("CARGO_BIN_EXE_herdr-rex"))
        .arg("--help")
        .output()
        .unwrap();
    assert!(output.status.success());
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("to-rex") && help.contains("to-herdr"));
}

fn transfer(args: &[&str], trusted: bool) -> std::process::Output {
    let dir = tempdir().unwrap();
    transfer_in(dir.path(), args, trusted, &[])
}

fn transfer_in(
    dir: &Path,
    args: &[&str],
    trusted: bool,
    fixture_env: &[(&str, &str)],
) -> std::process::Output {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/manager.sh");
    let rex = dir.join("rex");
    symlink(&fixture, &rex).unwrap();
    symlink(&fixture, dir.join("herdr")).unwrap();
    let path = env::join_paths([dir, Path::new("/usr/bin"), Path::new("/bin")]).unwrap();
    Command::new(env!("CARGO_BIN_EXE_herdr-rex"))
        .env_clear()
        .env("PATH", path)
        .env("HOME", dir)
        .env("REX_BIN", rex)
        .env("FIXTURE_TRUSTED", trusted.to_string())
        .envs(fixture_env.iter().copied())
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn remote_destination_uses_its_own_directories_and_targets() {
    // This path exists only on the remote machine.
    let remote_cwd = [("FIXTURE_CWD", "/Users/remote-only/project")];
    let local = tempdir().unwrap();
    let rejected = transfer_in(
        local.path(),
        &["--machine", "m1", "to-rex", "project"],
        true,
        &remote_cwd,
    );
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("local directory unavailable"));

    let remote = tempdir().unwrap();
    let created = transfer_in(
        remote.path(),
        &[
            "--machine",
            "m1",
            "--rex-server",
            "studio",
            "to-rex",
            "project",
        ],
        true,
        &[remote_cwd[0], ("FIXTURE_REMOTE", "1")],
    );
    assert!(
        created.status.success(),
        "{}",
        String::from_utf8_lossy(&created.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&created.stdout).trim(), "s2");
    let targets = std::fs::read_to_string(remote.path().join("targets")).unwrap();
    assert!(targets.contains("herdr --machine m1") && targets.contains("rex -S studio"));
}

#[test]
fn open_in_rex_rejects_remote_targets() {
    let dir = tempdir().unwrap();
    let result = transfer_in(
        dir.path(),
        &["--rex-server", "studio", "open-in-rex"],
        true,
        &[],
    );
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("use to-rex"));
}

#[test]
fn transfers_reported_conversations_in_both_directions() {
    for (cmd, id) in [("to-rex", "s2"), ("to-herdr", "w2")] {
        let result = transfer(&[cmd, "project"], true);
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&result.stdout).trim(), id);
    }
}

#[test]
fn rejects_untrusted_resume_before_creating_destination() {
    let result = transfer(&["to-herdr", "project"], false);
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("not approved"));
}

#[test]
fn missing_conversation_starts_a_new_one_or_uses_the_explicit_id() {
    let picker = transfer(&["to-herdr", "picker"], true);
    assert!(
        picker.status.success(),
        "{}",
        String::from_utf8_lossy(&picker.stderr)
    );
    assert!(String::from_utf8_lossy(&picker.stderr).contains("new claude conversation"));
    let exact = transfer(
        &[
            "to-herdr",
            "picker",
            "--pane",
            "b1",
            "--resume-id",
            "11111111-1111-4111-8111-111111111111",
        ],
        true,
    );
    assert!(
        exact.status.success(),
        "{}",
        String::from_utf8_lossy(&exact.stderr)
    );
}

#[test]
fn dry_run_accepts_only_a_pane_in_the_selected_workspace() {
    let missing = transfer(&["to-rex", "w1", "--pane", "unknown", "--dry-run"], true);
    assert!(!missing.status.success());
    let selected = transfer(&["to-rex", "w1", "--pane", "p1", "--dry-run"], true);
    assert!(selected.status.success());
    let plan: serde_json::Value = serde_json::from_slice(&selected.stdout).unwrap();
    assert_eq!(plan["tabs"][0]["panes"][0]["agent"]["program"], "codex");
}

const UUID: &str = "11111111-1111-4111-8111-111111111111";

#[test]
fn unreported_codex_conversation_is_found_by_thread_name_or_started_new() {
    let codex = tempdir().unwrap();
    let day = codex.path().join("sessions/2026/12/01");
    std::fs::create_dir_all(&day).unwrap();
    std::fs::write(
        codex.path().join("session_index.jsonl"),
        format!(r#"{{"id":"{UUID}","thread_name":"Write","updated_at":"2026-12-01"}}"#),
    )
    .unwrap();
    std::fs::write(
        day.join(format!("rollout-2026-12-01T00-00-00-{UUID}.jsonl")),
        r#"{"type":"session_meta","payload":{"cwd":"/tmp"}}"#,
    )
    .unwrap();
    let home = codex.path().to_str().unwrap();
    let dir = tempdir().unwrap();
    let resumed = transfer_in(
        dir.path(),
        &["to-rex", "project"],
        true,
        &[("FIXTURE_UNREPORTED", "1"), ("CODEX_HOME", home)],
    );
    assert!(
        resumed.status.success(),
        "{}",
        String::from_utf8_lossy(&resumed.stderr)
    );

    let empty = tempdir().unwrap();
    let dir = tempdir().unwrap();
    let started = transfer_in(
        dir.path(),
        &["to-rex", "project"],
        true,
        &[
            ("FIXTURE_UNREPORTED", "1"),
            ("FIXTURE_NEW_CONVERSATION", "1"),
            ("CODEX_HOME", empty.path().to_str().unwrap()),
        ],
    );
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    assert!(String::from_utf8_lossy(&started.stderr).contains("new codex conversation"));
}

#[test]
fn rex_splits_follow_the_herdr_layout() {
    let dir = tempdir().unwrap();
    let result = transfer_in(
        dir.path(),
        &["to-rex", "project"],
        true,
        &[("FIXTURE_LAYOUT", "1")],
    );
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    // p2 takes the right 40 percent of p1; p3 takes the lower half of p2.
    assert_eq!(
        std::fs::read_to_string(dir.path().join("splits")).unwrap(),
        "split -s s2 -b b2 --split=right --focus=false --ratio=40 --json --cwd /tmp\n\
         split -s s2 -b b3 --split=below --focus=false --ratio=50 --json --cwd /tmp\n"
    );
}

fn sync(dir: &Path, args: &[&str], fixture_env: &[(&str, &str)]) -> std::process::Output {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/manager.sh");
    symlink(&fixture, dir.join("herdr")).unwrap();
    symlink(&fixture, dir.join("rex")).unwrap();
    symlink(env!("CARGO_BIN_EXE_herdr-rex"), dir.join("herdr-rex")).unwrap();
    // The fixtures come first; jq and sh come from the caller's PATH.
    let inherited = env::var_os("PATH").unwrap_or_default();
    let path =
        env::join_paths(std::iter::once(dir.to_path_buf()).chain(env::split_paths(&inherited)))
            .unwrap();
    Command::new(Path::new(env!("CARGO_MANIFEST_DIR")).join("scripts/sync-to-rex.sh"))
        .env_clear()
        .env("PATH", path)
        .env("HOME", dir)
        .env("REX_BIN", dir.join("rex"))
        .env("FIXTURE_SYNC", "1")
        .envs(fixture_env.iter().copied())
        .args(args)
        .output()
        .unwrap()
}

fn read(dir: &Path, name: &str) -> String {
    std::fs::read_to_string(dir.join(name)).unwrap_or_default()
}

#[test]
fn sync_copies_this_mac_and_each_machine_that_is_a_rex_host() {
    let dir = tempdir().unwrap();
    let result = sync(dir.path(), &[], &[("FIXTURE_MACHINE", "1")]);
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(
        result.status.success(),
        "{stdout}{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(stdout.contains("local: created project s2"), "{stdout}");
    assert!(stdout.contains("remote: created project s2"), "{stdout}");
    let targets = read(dir.path(), "targets");
    assert!(targets.contains("herdr --machine m1") && targets.contains("rex -S studio"));
    assert!(
        !targets.contains("m2"),
        "a disabled machine was used: {targets}"
    );
}

#[test]
fn sync_skips_an_existing_session_unless_replacing_it() {
    let existing = [("FIXTURE_EXISTING", "1")];
    let skip = tempdir().unwrap();
    let result = sync(skip.path(), &[], &existing);
    assert!(result.status.success());
    assert!(String::from_utf8_lossy(&result.stdout).contains("local: skipped project"));
    assert_eq!(
        read(skip.path(), "killed") + &read(skip.path(), "new-calls"),
        ""
    );

    let preview = tempdir().unwrap();
    let result = sync(preview.path(), &["--dry-run", "--replace"], &existing);
    assert!(result.status.success());
    assert!(String::from_utf8_lossy(&result.stdout).contains("local: would recreate project"));
    assert_eq!(
        read(preview.path(), "killed") + &read(preview.path(), "new-calls"),
        ""
    );

    let replace = tempdir().unwrap();
    let result = sync(replace.path(), &["--replace"], &existing);
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    assert!(String::from_utf8_lossy(&result.stdout).contains("local: recreated project s2"));
    assert_eq!(read(replace.path(), "killed"), "s1\n");
}

#[test]
fn sync_rejects_unknown_options() {
    let dir = tempdir().unwrap();
    let result = sync(dir.path(), &["--all"], &[]);
    assert_eq!(result.status.code(), Some(2));
}
