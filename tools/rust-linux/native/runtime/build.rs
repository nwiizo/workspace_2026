use std::{env, error::Error, path::PathBuf, process::Command};

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo::rerun-if-changed=guest");
    println!("cargo::rerun-if-changed=src/wire.rs");
    println!("cargo::rerun-if-changed=build.rs");
    let compiler = env::var_os("RUSTC").ok_or("missing rustc")?;
    let mut build = match env::var_os("RUSTC_WRAPPER").filter(|p| !p.is_empty()) {
        Some(wrapper) => {
            let mut cmd = Command::new(wrapper);
            cmd.arg(compiler);
            cmd
        }
        None => Command::new(compiler),
    };
    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or("missing OUT_DIR")?);
    let status = build
        .args([
            "--edition=2024",
            "--target",
            "aarch64-unknown-linux-musl",
            "-Clinker=rust-lld",
            "-Copt-level=s",
            "-Cstrip=symbols",
            "-Cpanic=abort",
            "guest/main.rs",
            "-o",
        ])
        .arg(out.join("init-exec"))
        .status()?;
    if !status.success() {
        return Err("guest helper build failed. Install the Rust target with rustup target add aarch64-unknown-linux-musl".into());
    }
    Ok(())
}
