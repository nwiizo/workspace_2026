use std::{env, io, path::PathBuf, process::Command};
use wasm2rs::{TranspileOptions, Transpiler};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let bundle = "../target/embedded/unkernel.wasm";
    println!("cargo::rerun-if-changed={bundle}");
    println!("cargo::rerun-if-changed=exports.json");
    let out =
        PathBuf::from(env::var_os("OUT_DIR").ok_or_else(|| io::Error::other("missing OUT_DIR"))?);
    let wasm = out.join("identity.wasm");
    // Retain the original data segments and start function, but no guest execution paths.
    let status = Command::new("wasm-metadce")
        .args([bundle, "--all-features", "-f", "exports.json", "-o"])
        .arg(&wasm)
        .status()
        .map_err(|e| io::Error::new(e.kind(), format!("cannot run wasm-metadce: {e}")))?;
    if !status.success() {
        return Err(format!("wasm-metadce failed ({status})").into());
    }
    let transpiler =
        Transpiler::new(TranspileOptions::default().with_named_exports(true)).with_data_files(true);
    wasm2rs::build::run_to_dir(&transpiler, out, wasm, "identity")?;
    Ok(())
}
