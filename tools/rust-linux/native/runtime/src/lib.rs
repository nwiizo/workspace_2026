//! Linux processes and files inside an in-process, single-CPU Rust kernel.
#![doc = include_str!("../README.md")]
#[cfg(panic = "abort")]
compile_error!("rust-linux-native requires panic=unwind to retire guest tasks");

#[cfg(unix)]
mod engine;
mod fs;
mod host;
mod image;
mod machine;
mod mount;
mod network;
mod process;
mod program;
mod snapshot;
mod store;
mod tasks;
mod vsock;
mod wire;

#[cfg(unix)]
pub use engine::Engine;
pub use fs::{GuestFs, Metadata};
pub use image::Image;
pub use machine::{Config, Machine};
pub use mount::Mount;
pub use network::{GuestTcpStream, PublishedPort};
pub use process::{Child, ChildOutput, ChildStdin, Command, ExitStatus, Terminal};
pub use program::{Process, Program};
pub use snapshot::Snapshot;
pub use store::{CachedImage, ImageStore};

use std::io;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid guest argument")]
    InvalidArgument,
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error("guest task {0:#x} is not parked")]
    MissingTask(i64),
    #[error("guest task limit reached")]
    TaskLimit,
    #[error("guest kernel trapped: {0}")]
    Trap(#[from] rust_linux_kernel::Wasm2RsTrap),
    #[error("guest task stopped unexpectedly")]
    Stopped,
    #[error("kernel exited with code {0} before sending the command result")]
    KernelExit(i32),
    #[error("invalid guest protocol frame")]
    Protocol,
    #[error("guest command timed out")]
    Timeout,
    #[error("command output exceeded {0} bytes")]
    OutputLimit(usize),
    #[error("guest: {0}")]
    Guest(String),
    #[error("invalid machine configuration: {0}")]
    Configuration(&'static str),
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
pub struct Output {
    pub exit_code: u8,
    pub signal: Option<u8>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

impl Output {
    pub fn success(&self) -> bool {
        self.exit_code == 0 && self.signal.is_none()
    }
    pub fn stdout_lossy(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.stdout)
    }
    pub fn stderr_lossy(&self) -> std::borrow::Cow<'_, str> {
        String::from_utf8_lossy(&self.stderr)
    }
}
