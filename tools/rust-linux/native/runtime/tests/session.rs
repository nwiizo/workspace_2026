use rust_linux_native::{Error, Machine};

#[test]
fn a_machine_preserves_state_between_processes() -> Result<(), Error> {
    let vm = Machine::new()?;
    let wrote = vm
        .command("sh")
        .args(["-c", "printf first >/tmp/marker"])
        .output()?;
    assert_eq!(wrote.exit_code, 0);
    let read = vm.command("cat").arg("/tmp/marker").output()?;
    assert_eq!(read.stdout, b"first");
    Ok(())
}

#[test]
fn pipes_limit_timeout_and_recovery() -> Result<(), Error> {
    use std::io::{Read, Write};
    use std::time::Duration;
    let vm = Machine::new()?;
    let mut child = vm.command("cat").spawn()?;
    assert!(child.id() > 1);
    assert!(child.try_wait()?.is_none());
    let mut input = child.stdin.take().expect("stdin");
    input.write_all(&[0, 255, 42])?;
    drop(input);
    let mut bytes = Vec::new();
    child
        .stdout
        .take()
        .expect("stdout")
        .read_to_end(&mut bytes)?;
    assert_eq!(bytes, [0, 255, 42]);
    assert!(child.wait()?.success());
    assert_eq!(child.try_wait()?, Some(child.wait()?));
    let data: Vec<u8> = (0..=255).cycle().take(600_000).collect();
    let out = vm
        .command("cat")
        .stdin(data.clone())
        .timeout(Duration::from_secs(20))
        .output()?;
    assert_eq!(out.stdout.len(), data.len());
    assert_eq!(out.stdout, data);
    assert!(matches!(
        vm.command("yes").max_output_bytes(512).output(),
        Err(Error::OutputLimit(512))
    ));
    assert!(matches!(
        vm.command("sleep")
            .arg("10")
            .timeout(Duration::from_millis(150))
            .output(),
        Err(Error::Timeout)
    ));
    let mut child = vm
        .command("sleep")
        .arg("30")
        .timeout(Duration::from_secs(5))
        .spawn()?;
    child.kill()?;
    assert_eq!(child.wait()?.signal, Some(9));
    assert!(vm.command("true").status()?.success());
    Ok(())
}

#[test]
fn defaults_and_overrides_and_close() -> Result<(), Error> {
    use rust_linux_native::Config;
    let vm = Machine::boot(Config {
        env: [("GREETING".to_string(), "hi".to_string())].into(),
        current_dir: Some("/tmp".into()),
        ..Config::default()
    })?;
    let out = vm
        .command("sh")
        .args(["-c", r#"printf '%s|%s' "$GREETING" "$PWD""#])
        .output()?;
    assert_eq!(out.stdout, b"hi|/tmp");
    let out = vm
        .command("sh")
        .current_dir("/")
        .env("GREETING", "hello")
        .args(["-c", r#"printf '%s|%s' "$GREETING" "$PWD""#])
        .output()?;
    assert_eq!(out.stdout, b"hello|/");
    vm.close();
    assert!(vm.command("true").output().is_err());
    Ok(())
}

#[test]
fn readiness_does_not_drain_logs() -> Result<(), Error> {
    use std::time::Duration;
    let vm = Machine::boot(rust_linux_native::Config {
        randomize_addresses: true,
        ..Default::default()
    })?;
    assert_eq!(vm.fs().read("/proc/sys/kernel/randomize_va_space")?, b"2\n");
    let mut child = vm
        .command("sh")
        .args(["-c", "printf rea; sleep 0.05; printf dy; cat"])
        .spawn()?;
    let stdout = child.stdout.as_mut().expect("stdout");
    stdout.wait_for("ready", Duration::from_secs(4))?;
    assert!(matches!(
        stdout.wait_for("never", Duration::from_millis(20)),
        Err(Error::Timeout)
    ));
    let mut stdin = child.stdin.take().expect("stdin");
    std::io::Write::write_all(&mut stdin, b"ok")?;
    drop(stdin);
    assert_eq!(child.wait_with_output()?.stdout, b"readyok");
    let child = vm
        .command("sleep")
        .arg("30")
        .stdin(vec![0; 4 << 20])
        .spawn()?;
    std::thread::sleep(Duration::from_millis(100));
    drop(child);
    assert!(vm.command("true").status()?.success());
    Ok(())
}

#[test]
fn terminal_can_be_resized_and_process_stopped() -> Result<(), Error> {
    use std::time::Duration;
    let vm = Machine::new()?;
    let mut child = vm
        .command("sh")
        .args(["-c", "stty size; read x; stty size; sleep 30"])
        .terminal(Default::default())
        .timeout(Duration::from_secs(20))
        .spawn()?;
    child
        .stdout
        .as_mut()
        .expect("stdout")
        .wait_for("24 80", Duration::from_secs(5))?;
    child.resize(40, 120)?;
    std::io::Write::write_all(child.stdin.as_mut().expect("stdin"), b"done\n")?;
    child
        .stdout
        .as_mut()
        .expect("stdout")
        .wait_for("40 120", Duration::from_secs(5))?;
    let status = child.stop(Duration::from_millis(300))?;
    assert!(!status.success());
    Ok(())
}
