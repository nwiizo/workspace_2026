use rust_linux_native::{Error, Machine, Snapshot};

#[test]
fn restores_parked_processes_and_divergent_files() -> Result<(), Error> {
    let vm = Machine::new()?;
    let run = vm.exec(
        "sh",
        [
            "-c",
            "echo original >/tmp/state; sleep 120 </dev/null >/dev/null 2>&1 & echo $! >/tmp/pid",
        ],
    )?;
    assert!(run.success(), "{run:?}");
    let snap = vm.snapshot()?;
    let mut bytes = Vec::new();
    snap.write_to(&mut bytes)?;
    assert!(bytes.len() < snap.memory_bytes());
    let a = Snapshot::read_from(&bytes[..])?.restore()?;
    let b = snap.restore()?;
    let changed = a.exec(
        "sh",
        [
            "-c",
            "kill -0 \"$(cat /tmp/pid)\" && echo changed >/tmp/state",
        ],
    )?;
    assert!(changed.success(), "{changed:?}");
    assert_eq!(a.exec("cat", ["/tmp/state"])?.stdout, b"changed\n");
    assert_eq!(b.exec("cat", ["/tmp/state"])?.stdout, b"original\n");
    assert_eq!(vm.exec("cat", ["/tmp/state"])?.stdout, b"original\n");
    bytes.pop();
    assert!(Snapshot::read_from(&bytes[..]).is_err());
    Ok(())
}
