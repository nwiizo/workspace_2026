use sha2::{Digest, Sha256};
use std::{
    env,
    error::Error,
    fs,
    path::{Path, PathBuf},
};
use wasm2rs::{SplitOptions, TranspileOptions, Transpiler};
use wasmparser::{Parser, Payload};

const BUNDLE: &str = "../../../target/embedded/unkernel.wasm";
const SHA256: &str = "a0a4efd7c0d321fab7fb1d287659550586fc7aad0cd41c645fe0e3f090ba12ab";

fn prepare(out: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let mut wasm =
        fs::read(BUNDLE).map_err(|e| format!("{BUNDLE}: {e}. See README.md for setup"))?;
    if format!("{:x}", Sha256::digest(&wasm)) != SHA256 {
        return Err("unexpected unkernel.wasm SHA-256".into());
    }
    let mut imports = None;
    let mut initrd = None;
    for part in Parser::new(0).parse_all(&wasm) {
        match part? {
            Payload::ImportSection(section) => imports = Some(section.range()),
            Payload::CustomSection(s) if s.name() == "unkernel.initrd" => initrd = Some(s.data()),
            _ => {}
        }
    }
    fs::write(out.join("initrd"), initrd.ok_or("missing initrd")?)?;

    // Route WASI through our in-memory host. wasm2rs otherwise binds it to
    // the real process, including argv, filesystem and process::exit.
    let range = imports.ok_or("missing imports")?;
    let section = &mut wasm[usize::try_from(range.start)?..usize::try_from(range.end)?];
    let wasi = b"wasi_snapshot_preview1";
    let mut count = 0;
    for i in 0..=section.len() - wasi.len() {
        if section[i..].starts_with(wasi) {
            section[i] = b'h';
            count += 1;
        }
    }
    if count != 13 {
        return Err(format!("expected 13 WASI imports, found {count}").into());
    }
    let input = out.join("guest.wasm");
    fs::write(&input, wasm)?;
    Ok(input)
}

// Compile the large module once in this crate. A generic Instance would
// monomorphize the whole kernel on every change to the host program.
fn specialize(dir: &Path) -> Result<(), Box<dyn Error>> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        if path.extension().is_some_and(|ext| ext == "rs") {
            let source = fs::read_to_string(&path)?
                .replace("impl<H: Imports> Instance<H>", "impl Instance")
                .replace("struct Instance<H: Imports>", "struct Instance")
                .replace("imports: H", "imports: Box<dyn Imports>");
            fs::write(path, source)?;
        }
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn Error>> {
    println!("cargo::rerun-if-changed={BUNDLE}");
    println!("cargo::rerun-if-changed=build.rs");
    let out = PathBuf::from(env::var_os("OUT_DIR").ok_or("missing OUT_DIR")?);
    let input = prepare(&out)?;
    let options = TranspileOptions::default()
        .with_named_imports(true)
        .with_named_exports(true)
        .with_import_memory(true)
        .with_jobs(2);
    let transpiler = Transpiler::new(options)
        .with_split(SplitOptions {
            funcs_per_file: 128,
            max_bytes_per_file: 1_048_576,
        })
        .with_data_files(true);
    wasm2rs::build::run_to_dir(&transpiler, &out, input, "kernel")?;
    specialize(&out.join("kernel"))
}
