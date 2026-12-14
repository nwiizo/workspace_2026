//! Single-CPU kernel compiled into the host binary.
#[allow(clippy::all, dead_code)]
mod kernel {
    include!(concat!(env!("OUT_DIR"), "/kernel/lib.rs"));
}

pub use kernel::{Imports, Instance, Wasm2RsTrap};
pub static INITRD: &[u8] = include_bytes!(concat!(env!("OUT_DIR"), "/initrd"));
