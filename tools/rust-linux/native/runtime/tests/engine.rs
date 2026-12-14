#![cfg(unix)]

use rust_linux_native::{Engine, Image, ImageStore, Machine};
use std::{
    io::{self, Read, Write},
    os::unix::net::UnixStream,
    path::Path,
    process::Command,
    time::Duration,
};

fn request(socket: &Path, method: &str, path: &str, body: &str) -> io::Result<String> {
    let mut connection = UnixStream::connect(socket)?;
    connection.set_read_timeout(Some(Duration::from_secs(30)))?;
    write!(
        connection,
        "{method} /v1.47/{path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )?;
    let mut response = String::new();
    connection.read_to_string(&mut response)?;
    Ok(response)
}

fn fixture(dir: &Path) -> Result<Engine, Box<dyn std::error::Error>> {
    let store = ImageStore::new(dir.join("store"));
    let mut tar = Vec::new();
    Machine::new()?.copy_from("/bin", &mut tar)?;
    store.put("example:local", &Image::from_tar(&tar[..])?)?;
    Ok(Engine::listen(dir.join("docker.sock"), store)?)
}

#[test]
fn engine_uses_private_socket_and_real_processes() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir_in("/tmp")?;
    let engine = fixture(dir.path())?;
    let path = dir.path().join("docker.sock");
    let create = request(
        &path,
        "POST",
        "containers/create?name=a",
        r#"{"Image":"example:local","Cmd":["/bin/sh","-c","echo ready; exit 42"]}"#,
    )?;
    assert!(create.starts_with("HTTP/1.1 201"), "{create}");
    assert!(request(&path, "POST", "containers/a/start", "")?.starts_with("HTTP/1.1 204"));
    let waited = request(&path, "POST", "containers/a/wait", "")?;
    assert!(waited.contains("\"StatusCode\":42"), "{waited}");
    assert!(request(&path, "GET", "containers/a/logs?stdout=1", "")?.contains("ready"));
    assert!(request(&path, "DELETE", "containers/a", "")?.starts_with("HTTP/1.1 204"));
    assert!(request(&path, "GET", "containers/a/json", "")?.starts_with("HTTP/1.1 404"));
    drop(engine);
    assert!(!path.exists());
    Ok(())
}

#[test]
#[ignore = "requires the Docker CLI, isolated from the system daemon and credentials"]
fn docker_cli() -> Result<(), Box<dyn std::error::Error>> {
    let dir = tempfile::tempdir_in("/tmp")?;
    let _engine = fixture(dir.path())?;
    let docker = |args: &[&str]| -> io::Result<std::process::Output> {
        eprintln!("docker {args:?}");
        let out = Command::new("docker")
            .env_clear()
            .env("HOME", dir.path())
            .env("DOCKER_CONFIG", dir.path())
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .arg("-H")
            .arg(format!("unix://{}/docker.sock", dir.path().display()))
            .args(args)
            .output()?;
        eprintln!("{out:?}");
        Ok(out)
    };
    assert!(
        docker(&["images", "--format", "{{.Repository}}"])?
            .status
            .success()
    );
    assert!(
        docker(&[
            "image",
            "inspect",
            "example:local",
            "--format",
            "{{.Architecture}}"
        ])?
        .status
        .success()
    );
    let out = docker(&[
        "run",
        "--rm",
        "example:local",
        "/bin/sh",
        "-c",
        "echo hi; echo error >&2; exit 7",
    ])?;
    assert_eq!(out.status.code(), Some(7));
    assert_eq!(out.stdout, b"hi\n");
    assert_eq!(out.stderr, b"error\n");
    assert!(
        docker(&[
            "run",
            "-d",
            "--name",
            "service",
            "example:local",
            "/bin/sh",
            "-c",
            "echo ready; exec /bin/sleep 120"
        ])?
        .status
        .success()
    );
    assert_eq!(
        docker(&["ps", "--format", "{{.Names}}"])?.stdout,
        b"service\n"
    );
    assert_eq!(
        docker(&["inspect", "service", "--format", "{{.State.Running}}"])?.stdout,
        b"true\n"
    );
    assert_eq!(
        docker(&["exec", "service", "/bin/echo", "inside"])?.stdout,
        b"inside\n"
    );
    assert_eq!(docker(&["logs", "service"])?.stdout, b"ready\n");
    let source = dir.path().join("fixture");
    let dest = dir.path().join("result");
    std::fs::write(&source, [0, 255, 97])?;
    assert!(
        docker(&["cp", source.to_str().expect("path"), "service:/bin/fixture"])?
            .status
            .success()
    );
    assert!(
        docker(&["cp", "service:/bin/fixture", dest.to_str().expect("path")])?
            .status
            .success()
    );
    assert_eq!(std::fs::read(dest)?, [0, 255, 97]);
    assert!(docker(&["stop", "-t", "1", "service"])?.status.success());
    assert!(docker(&["rm", "service"])?.status.success());
    Ok(())
}
