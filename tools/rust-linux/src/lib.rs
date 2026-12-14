//! Run Linux commands inside this process. The first boot downloads a pinned
//! kernel bundle. No host mounts or guest network are configured.
#![cfg_attr(doctest, doc = include_str!("../README.md"))]

mod embedded;

use cloaksh::{CloakConfig, CloakShell, SnapshotMode};
use unkernel_rs::{ExecOptions, Vm, VmConfig};

pub use cloaksh::{HostContext, RegisteredProgram as Program};
pub use unkernel_rs::ExecResult as Output;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("could not boot Linux: {0}")]
    Boot(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("guest command failed: {0}")]
    Exec(#[source] Box<dyn std::error::Error + Send + Sync>),
    #[error("host program setup failed: {0}")]
    Program(#[from] cloaksh::CloakError),
    #[error("cannot stage embedded kernel: {0}")]
    Stage(#[from] std::io::Error),
    #[error("embedded kernel checksum does not match this version of unkernel")]
    BundleChecksum,
    #[error("cannot unpack the embedded root filesystem: {0}")]
    Rootfs(String),
}

/// A Linux guest. Files and processes are shared across commands on this instance.
pub struct Linux(Guest);

enum Guest {
    Plain(Box<Vm>),
    Embedded(Box<Vm>),
    Programs(Box<CloakShell>),
}

fn minimal() -> VmConfig {
    VmConfig {
        distro: None,
        ..VmConfig::default()
    }
}

impl Linux {
    /// Boot the minimal system packaged with unkernel.
    pub fn new() -> Result<Self, Error> {
        Self::boot(minimal())
    }

    /// Fetch a linux/arm64 OCI image and run commands in its root filesystem.
    pub fn from_image(reference: impl Into<String>) -> Result<Self, Error> {
        Self::boot(VmConfig {
            image: Some(reference.into()),
            ..minimal()
        })
    }

    fn boot(config: VmConfig) -> Result<Self, Error> {
        let vm = Vm::boot(config).map_err(|e| Error::Boot(e.into()))?;
        Ok(Self(Guest::Plain(Box::new(vm))))
    }

    /// Install Rust callbacks as guest executables. Any guest process can call
    /// them. Treat all arguments and streams as untrusted input.
    pub fn with_programs(programs: impl IntoIterator<Item = Program>) -> Result<Self, Error> {
        let shell = CloakShell::boot(CloakConfig {
            vm: minimal(),
            programs: programs.into_iter().collect(),
            snapshot_mode: SnapshotMode::Manual,
            ..CloakConfig::default()
        })?;
        Ok(Self(Guest::Programs(Box::new(shell))))
    }

    /// Set up a command in the guest. No shell is added to the argument list.
    pub fn command(&self, program: impl Into<String>) -> Command<'_> {
        let options = if matches!(self.0, Guest::Embedded(_)) {
            ExecOptions::new("/bin/chroot", [embedded::ROOT.to_owned(), program.into()])
        } else {
            ExecOptions::new(program, std::iter::empty::<String>())
        };
        Command {
            guest: &self.0,
            options,
        }
    }
}

/// A guest program, its literal arguments and input.
pub struct Command<'a> {
    guest: &'a Guest,
    options: ExecOptions,
}

impl Command<'_> {
    pub fn arg(&mut self, value: impl Into<String>) -> &mut Self {
        self.options.args.push(value.into());
        self
    }

    pub fn args(&mut self, values: impl IntoIterator<Item = impl Into<String>>) -> &mut Self {
        self.options.args.extend(values.into_iter().map(Into::into));
        self
    }

    pub fn stdin(&mut self, bytes: impl Into<Vec<u8>>) -> &mut Self {
        self.options.stdin = Some(bytes.into());
        self
    }

    /// Capture both streams. A nonzero exit code is returned in the output.
    pub fn output(&self) -> Result<Output, Error> {
        let vm = match self.guest {
            Guest::Plain(vm) | Guest::Embedded(vm) => vm.as_ref(),
            Guest::Programs(shell) => shell.inner_vm()?,
        };
        vm.exec(&self.options).map_err(|e| Error::Exec(e.into()))
    }
}
