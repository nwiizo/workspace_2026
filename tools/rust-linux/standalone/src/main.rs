//! A single-file Linux runner with the kernel and an OCI root filesystem embedded.
use rust_linux::Linux;
use std::io::{self, Write};
use std::process::ExitCode;

fn main() -> Result<ExitCode, Box<dyn std::error::Error>> {
    let mut args = std::env::args_os()
        .skip(1)
        .map(|arg| {
            arg.into_string()
                .map_err(|_| "guest arguments must be UTF-8")
        })
        .collect::<Result<Vec<_>, _>>()?
        .into_iter();
    let Some(program) = args.next() else {
        eprintln!("usage: rust-linux-standalone PROGRAM [ARG ...]");
        return Ok(ExitCode::from(2));
    };
    let vm = Linux::from_embedded(
        include_bytes!("../../target/embedded/unkernel.wasm"),
        include_bytes!("../../target/embedded/rootfs.tar"),
    )?;
    let output = vm.command(program).args(args).output()?;
    io::stdout().write_all(&output.stdout)?;
    io::stderr().write_all(&output.stderr)?;
    let code = output
        .exit_code
        .or_else(|| output.signal.map(|sig| 128 + sig))
        .unwrap_or(1);
    Ok(ExitCode::from(u8::try_from(code)?))
}
