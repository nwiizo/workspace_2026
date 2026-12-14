//! Read the pinned kernel's ABI and Linux banner from transpiled Rust.
use std::ffi::CStr;

#[allow(clippy::all, dead_code)]
mod kernel {
    include!(concat!(env!("OUT_DIR"), "/identity/lib.rs"));
}

struct Memory(Vec<u8>);

impl kernel::Imports for Memory {
    fn memory(&self) -> &[u8] {
        &self.0
    }

    fn memory_mut(&mut self) -> &mut Vec<u8> {
        &mut self.0
    }
}

fn identity() -> Result<(i32, String), Box<dyn std::error::Error>> {
    // The pinned base module imports env.memory with a minimum of 175 Wasm pages.
    let mut kernel = kernel::Instance::new(Memory(vec![0; 175 * 65536]));
    let abi = kernel.kw_abi_version();
    let pointer = usize::try_from(kernel.linux_banner())?;
    let bytes = kernel
        .memory()
        .get(pointer..)
        .ok_or("invalid linux_banner pointer")?;
    let banner = CStr::from_bytes_until_nul(bytes)?.to_str()?;
    Ok((abi, banner.trim_end().to_owned()))
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (abi, banner) = identity()?;
    println!("unkernel ABI {abi}\n{banner}");
    Ok(())
}

#[test]
fn reads_identity_from_the_pinned_kernel() -> Result<(), Box<dyn std::error::Error>> {
    let (abi, banner) = identity()?;
    assert_eq!(abi, 4);
    assert!(banner.starts_with("Linux version 7.3.4+ "), "{banner}");
    Ok(())
}
