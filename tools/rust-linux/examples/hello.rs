use rust_linux::Linux;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let vm = Linux::new()?;
    let output = vm
        .command("sh")
        .args(["-c", "uname -sm && echo hello"])
        .output()?;
    if output.exit_code != Some(0) {
        return Err(format!("guest command failed: {}", output.stderr_lossy()).into());
    }
    print!("{}", output.stdout_lossy());
    Ok(())
}
