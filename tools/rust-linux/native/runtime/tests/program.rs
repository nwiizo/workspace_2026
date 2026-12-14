use rust_linux_native::{Config, Machine, Program};
use std::{
    io::{Read, Write},
    time::Duration,
};

#[test]
fn callback_uses_guest_pipes_files_and_context() -> Result<(), Box<dyn std::error::Error>> {
    let upper = Program::new("rust_upper", |ctx| {
        let mut input = Vec::new();
        ctx.stdin().read_to_end(&mut input)?;
        input.make_ascii_uppercase();
        ctx.write("output", &input)?;
        let data = ctx.read("output")?;
        ctx.stdout().write_all(&data)?;
        let message = format!(
            "{}|{}|{}",
            ctx.current_dir,
            ctx.args.join("/"),
            ctx.env["X"]
        );
        ctx.stderr().write_all(message.as_bytes())?;
        Ok(31)
    })?;
    let vm = Machine::boot(Config {
        programs: vec![upper],
        timeout: Some(Duration::from_secs(20)),
        ..Default::default()
    })?;
    let out = vm
        .command("sh")
        .current_dir("/tmp")
        .args(["-c", "printf hello | X=one rust_upper 'a b' c | cat"])
        .output()?;
    assert_eq!(out.stdout, b"HELLO", "{out:?}");
    assert_eq!(out.stderr, b"/tmp|a b/c|one");
    assert_eq!(vm.fs().read("/tmp/output")?, b"HELLO");
    let out = vm
        .command("rust_upper")
        .current_dir("/tmp")
        .env("X", "two")
        .stdin([0, 255, 97])
        .output()?;
    assert_eq!(out.exit_code, 31, "{out:?}");
    assert_eq!(out.stdout, [0, 255, 65]);
    Ok(())
}
