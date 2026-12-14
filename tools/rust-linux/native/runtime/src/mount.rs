//! Live host directories over the guest's 9P2000.L driver.
mod protocol;

use crate::{Error, Machine, Result, vsock::Stream};
use cap_std::{ambient_authority, fs::Dir};
use std::{io, path::Path, sync::Arc};

pub(crate) const PORT: u32 = 564;

/// A directory opened once on the host. Read-only unless explicitly enabled.
/// Only share dedicated directories containing ordinary files.
#[derive(Clone, Debug)]
pub struct Mount {
    dir: Arc<Dir>,
    target: String,
    writable: bool,
}

impl Mount {
    pub(crate) fn covers_programs(&self) -> bool {
        Path::new("/usr/bin").starts_with(&self.target)
            || Path::new(&self.target).starts_with("/usr/bin")
    }
    pub fn new(host: impl AsRef<Path>, target: impl Into<String>) -> Result<Self> {
        let target = target.into();
        if !target.starts_with('/')
            || target.contains([',', '\0'])
            || target[1..].split('/').any(|s| matches!(s, "" | "." | ".."))
        {
            return Err(Error::InvalidArgument);
        }
        let dir = Dir::open_ambient_dir(host, ambient_authority())?;
        Ok(Self {
            dir: Arc::new(dir),
            target,
            writable: false,
        })
    }
    pub fn writable(mut self) -> Self {
        self.writable = true;
        self
    }

    pub(crate) fn install(&self, vm: &Machine, index: usize, prefix: &str) -> Result<()> {
        let target = format!("{prefix}{}", self.target);
        vm.fs().create_dir_all(&target)?;
        let mut cmd = vm.command("/usr/bin/kwbox");
        cmd.args(["9p", &index.to_string(), &target])
            .timeout(vm.config.boot_timeout);
        if !self.writable {
            cmd.arg("ro");
        }
        let out = cmd.output()?;
        if !out.success() {
            return Err(Error::Guest(out.stderr_lossy().into_owned()));
        }
        Ok(())
    }
}
pub(crate) fn validate(mounts: &[Mount]) -> Result<()> {
    let mut paths = std::collections::BTreeSet::new();
    for mount in mounts {
        if !paths.insert(&mount.target) {
            return Err(Error::Configuration("duplicate mount point"));
        }
    }
    Ok(())
}

pub(crate) fn serve(mounts: &[Mount], mut stream: Stream) -> io::Result<()> {
    protocol::Session::default().run(mounts, &mut stream)
}
