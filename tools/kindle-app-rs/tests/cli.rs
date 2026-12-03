use std::process::Command;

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
    use std::{fs, os::unix::fs::PermissionsExt};
    let directory = tempfile::tempdir().unwrap();
    let input = directory.path();
    for page in ["page_10.png", "page_2.png"] {
        image::GrayImage::new(16, 16)
            .save(input.join(page))
            .unwrap();
    }
    let executable = input.join("tesseract");
    fs::write(&executable, "#!/bin/sh\nprintf '本文\\n'\n").unwrap();
    fs::set_permissions(&executable, fs::Permissions::from_mode(0o700)).unwrap();
    let run = || {
        Command::new(env!("CARGO_BIN_EXE_kindle-capture"))
            .current_dir(input)
            .env("PATH", input)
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

    fs::write(&executable, "#!/bin/sh\necho 'missing model' >&2\nexit 1\n").unwrap();
    let failure = run();
    assert!(!failure.status.success());
    assert!(
        String::from_utf8(failure.stderr)
            .unwrap()
            .contains("missing model")
    );
    assert_eq!(fs::read_to_string(input.join("book.md")).unwrap(), text);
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
