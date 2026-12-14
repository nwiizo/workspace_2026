use std::{fs, path::Path, process::Command};

#[cfg(unix)]
fn install_command(directory: &Path, name: &str, script: &str) {
    use std::os::unix::fs::PermissionsExt;

    let path = directory.join(name);
    fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn cli_in(directory: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_kindle-capture"));
    command.current_dir(directory).env("PATH", directory);
    command
}

#[test]
fn help_exposes_the_complete_workflow() {
    let output = Command::new(env!("CARGO_BIN_EXE_kindle-capture"))
        .arg("--help")
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();

    assert!(output.status.success());
    for command in ["web", "app", "pdf", "transcribe", "trim", "dedupe-tail"] {
        assert!(
            stdout.contains(command),
            "missing {command} in help: {stdout}"
        );
    }
}

#[cfg(unix)]
#[test]
fn transcript_orders_screens_and_preserves_the_previous_result_on_ocr_failure() {
    let directory = tempfile::tempdir().unwrap();
    let input = directory.path();
    for page in ["page_10.png", "page_2.png"] {
        image::GrayImage::new(16, 16)
            .save(input.join(page))
            .unwrap();
    }
    install_command(input, "tesseract", "printf '本文\\n'");
    let run = || {
        cli_in(input)
            .args([
                "transcribe",
                "--input",
                ".",
                "--output",
                "book.md",
                "--crop",
                "2,2,14,14",
                "--overwrite",
            ])
            .output()
            .unwrap()
    };
    assert!(run().status.success());
    let text = fs::read_to_string(input.join("book.md")).unwrap();
    assert!(text.find("page_2.png").unwrap() < text.find("page_10.png").unwrap());
    assert_eq!(text.matches("本文").count(), 2);

    install_command(input, "tesseract", "echo 'missing model' >&2\nexit 1");
    let failure = run();
    assert!(!failure.status.success());
    assert!(
        String::from_utf8(failure.stderr)
            .unwrap()
            .contains("missing model")
    );
    assert_eq!(fs::read_to_string(input.join("book.md")).unwrap(), text);
}

#[cfg(target_os = "macos")]
fn app_with_screenshots(root: &Path) -> Command {
    install_command(root, "osascript", "echo true");
    install_command(
        root,
        "screencapture",
        r#"for shot in shot-*.png; do exec /bin/mv "$shot" "$6"; done"#,
    );
    let mut command = cli_in(root);
    command.args([
        "app",
        "--book=fixture",
        "--output=pages",
        "--region=0,0,64,64",
        "--initial-wait=0",
        "--wait=0",
    ]);
    command
}

#[cfg(target_os = "macos")]
#[test]
fn app_keeps_the_first_screenshot_if_decoding_fails() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::write(root.join("shot-0.png"), b"invalid PNG").unwrap();

    let result = app_with_screenshots(root).output().unwrap();
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert_eq!(result.status.code(), Some(1));
    assert!(stderr.contains("failed to open screenshot: pages/page_0001.png"));
    assert_eq!(stderr.matches("page_0001.png").count(), 1, "{stderr}");
    assert_eq!(
        fs::read(root.join("pages/page_0001.png")).unwrap(),
        b"invalid PNG"
    );
    assert!(!root.join("pages/metadata.json").exists());
}

#[cfg(target_os = "macos")]
#[test]
fn app_compares_each_attempt_with_the_last_saved_page() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    // 12 is skipped. Comparing 14 with 12 instead of 10 would skip it too.
    for (index, value) in [10, 12, 14, 14, 14].into_iter().enumerate() {
        image::GrayImage::from_pixel(64, 64, image::Luma([value]))
            .save(root.join(format!("shot-{index}.png")))
            .unwrap();
    }
    fs::write(
        root.join("config.yaml"),
        "app_capture:
  duplicate_diff_mean: 0
  duplicate_size_ratio: null
  duplicate_limit: 2
  min_pages: 4
",
    )
    .unwrap();
    let result = app_with_screenshots(root)
        .args(["--dup-diff-mean", "2", "--max-pages", "3"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let output = root.join("pages");
    let metadata: serde_json::Value =
        serde_json::from_slice(&fs::read(output.join("metadata.json")).unwrap()).unwrap();
    assert_eq!(metadata["total_pages"], 2);
    assert_eq!(metadata["pages"][0]["hash"], "0000000000000000");
    assert!(metadata["pages"][0]["mean_diff"].is_null());
    assert_eq!(metadata["pages"][1]["file"], "page_0002.png");
    assert_eq!(metadata["pages"][1]["mean_diff"], 4.0);
    assert!(!root.join("shot-4.png").exists());
    assert_eq!(fs::read_dir(output).unwrap().count(), 3);
}

#[test]
fn dedupe_compares_adjacent_pages_and_respects_the_configured_minimum() {
    let directory = tempfile::tempdir().unwrap();
    let root = directory.path();
    fs::write(
        root.join("config.yaml"),
        "app_capture:\n  min_pages: 3\n  duplicate_diff_mean: 0\n  duplicate_size_ratio: null\n",
    )
    .unwrap();
    for (page, value) in [(1, 6), (2, 8), (3, 10), (4, 12), (5, 14)] {
        image::GrayImage::from_pixel(64, 64, image::Luma([value]))
            .save(root.join(format!("page_{page}.png")))
            .unwrap();
    }
    let result = cli_in(root)
        .args(["dedupe-tail", "--input", ".", "--dup-diff-mean", "2"])
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stdout = String::from_utf8(result.stdout).unwrap();
    assert_eq!(
        stdout.lines().skip(1).collect::<Vec<_>>(),
        ["./page_4.png", "./page_5.png"]
    );
    assert!(!root.join(".dedupe-trash").exists());
}

#[test]
fn invalid_duplicate_thresholds_are_reported_before_work_starts() {
    let directory = tempfile::tempdir().unwrap();
    for (flag, label) in [
        ("--dup-diff-mean=inf", "mean difference"),
        ("--dup-size-kb=-1", "size threshold"),
        ("--dup-size-ratio=NaN", "size ratio"),
    ] {
        for (args, prefix) in [
            (["dedupe-tail", "--input", "."], ""),
            #[cfg(target_os = "macos")]
            (["app", "--book", "fixture"], "duplicate "),
        ] {
            let result = cli_in(directory.path())
                .args(args)
                .arg(flag)
                .output()
                .unwrap();
            assert_eq!(result.status.code(), Some(1));
            assert_eq!(
                String::from_utf8(result.stderr).unwrap().trim(),
                format!("kindle-capture: {prefix}{label} must be a non-negative finite number")
            );
        }
    }
}

#[test]
fn invalid_subcommand_returns_clap_usage_error() {
    let status = Command::new(env!("CARGO_BIN_EXE_kindle-capture"))
        .arg("unknown")
        .status()
        .unwrap();

    assert_eq!(status.code(), Some(2));
}

#[test]
fn web_help_exposes_the_normal_chrome_debug_port() {
    let output = Command::new(env!("CARGO_BIN_EXE_kindle-capture"))
        .args(["web", "--help"])
        .output()
        .unwrap();
    let stdout = String::from_utf8(output.stdout).unwrap();

    assert!(output.status.success());
    assert!(stdout.contains("--debug-port"));
    assert!(stdout.contains("9445"));
}

#[test]
fn explicitly_missing_config_is_reported_before_work_starts() {
    let output = Command::new(env!("CARGO_BIN_EXE_kindle-capture"))
        .args([
            "--config",
            "definitely-not-present.yaml",
            "pdf",
            "--input",
            "also-not-present",
        ])
        .output()
        .unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();

    assert_eq!(output.status.code(), Some(1));
    assert!(stderr.contains("config file does not exist"));
}
