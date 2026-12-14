//! Guest operations use absolute BusyBox paths. Only the kernel resolves
//! symlinks. A guest path is never passed to a host filesystem function.
use crate::{Error, Machine, Output, Result};
use std::{
    io::{Read, Write},
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

#[derive(Debug, Clone)]
pub struct Metadata {
    pub mode: u32,
    pub len: u64,
    pub uid: u32,
    pub gid: u32,
    pub modified: i64,
    pub inode: u64,
    pub links: u64,
}
impl Metadata {
    pub fn is_dir(&self) -> bool {
        self.mode & 0o170000 == 0o040000
    }
    pub fn is_file(&self) -> bool {
        self.mode & 0o170000 == 0o100000
    }
    pub fn is_symlink(&self) -> bool {
        self.mode & 0o170000 == 0o120000
    }
}

pub struct GuestFs<'a>(&'a Machine);

fn path(name: impl AsRef<Path>) -> Result<String> {
    let raw = name.as_ref().to_str().ok_or(Error::InvalidArgument)?;
    if raw == "." || raw == "/" {
        return Ok("/".into());
    }
    let name = raw.strip_prefix('/').unwrap_or(raw);
    if name.contains('\0') || name.split('/').any(|part| matches!(part, "" | "." | "..")) {
        return Err(Error::InvalidArgument);
    }
    Ok(format!("/{name}"))
}

fn checked(out: Output) -> Result<Vec<u8>> {
    if out.success() {
        Ok(out.stdout)
    } else {
        Err(Error::Guest(out.stderr_lossy().trim().to_string()))
    }
}

impl Machine {
    pub fn fs(&self) -> GuestFs<'_> {
        GuestFs(self)
    }

    /// Unpack an archive inside the guest. Never unpack a guest archive on the host.
    pub fn copy_to(&self, dir: impl AsRef<Path>, mut tar: impl Read) -> Result<()> {
        let target = path(dir)?;
        self.fs().create_dir_all(&target)?;
        let mut child = self
            .fs()
            .busybox()
            .args(["tar", "-C", &target, "-xf", "-"])
            .spawn()?;
        {
            let mut stdin = child.stdin.take().ok_or(Error::Stopped)?;
            std::io::copy(&mut tar, &mut stdin)?;
        }
        checked(child.wait_with_output()?)?;
        Ok(())
    }

    pub fn copy_from(&self, name: impl AsRef<Path>, mut writer: impl Write) -> Result<()> {
        let full = path(name)?;
        let (dir, base) = full.rsplit_once('/').ok_or(Error::InvalidArgument)?;
        let dir = if dir.is_empty() { "/" } else { dir };
        let base = if base.is_empty() { "." } else { base };
        let mut child = self
            .fs()
            .busybox()
            .args(["tar", "-C", dir, "-cf", "-", "--", base])
            .spawn()?;
        child.stdin.take();
        {
            let mut stdout = child.stdout.take().ok_or(Error::Stopped)?;
            std::io::copy(&mut stdout, &mut writer)?;
        }
        checked(child.wait_with_output()?)?;
        Ok(())
    }
}

impl GuestFs<'_> {
    fn busybox(&self) -> crate::Command {
        let mut cmd = self.0.command(if self.0.config.image.is_some() {
            "/.rust-linux/busybox"
        } else {
            "/bin/busybox"
        });
        cmd.user("root").current_dir("/");
        cmd
    }
    fn call(&self, args: &[&str]) -> Result<Vec<u8>> {
        checked(self.busybox().args(args.iter().copied()).output()?)
    }
    fn change(&self, args: &[&str]) -> Result<()> {
        self.call(args).map(|_| ())
    }
    pub fn read(&self, name: impl AsRef<Path>) -> Result<Vec<u8>> {
        self.call(&["cat", &path(name)?])
    }
    pub fn read_to_string(&self, name: impl AsRef<Path>) -> Result<String> {
        String::from_utf8(self.read(name)?).map_err(|_| Error::Guest("not UTF-8".into()))
    }
    pub fn write(&self, name: impl AsRef<Path>, data: impl AsRef<[u8]>) -> Result<()> {
        let program = if self.0.config.image.is_some() {
            "/.rust-linux/busybox"
        } else {
            "/bin/busybox"
        };
        let out = self
            .busybox()
            .args([
                "sh",
                "-c",
                r#""$2" cat >"$1""#,
                "write",
                &path(name)?,
                program,
            ])
            .stdin(data.as_ref())
            .output()?;
        checked(out).map(|_| ())
    }
    pub fn create_dir(&self, name: impl AsRef<Path>) -> Result<()> {
        self.change(&["mkdir", &path(name)?])
    }
    pub fn create_dir_all(&self, name: impl AsRef<Path>) -> Result<()> {
        self.change(&["mkdir", "-p", &path(name)?])
    }
    pub fn remove_file(&self, name: impl AsRef<Path>) -> Result<()> {
        self.change(&["rm", &path(name)?])
    }
    pub fn remove_dir(&self, name: impl AsRef<Path>) -> Result<()> {
        self.change(&["rmdir", &path(name)?])
    }
    pub fn rename(&self, old: impl AsRef<Path>, new: impl AsRef<Path>) -> Result<()> {
        self.change(&["mv", "-T", &path(old)?, &path(new)?])
    }
    pub fn hard_link(&self, old: impl AsRef<Path>, new: impl AsRef<Path>) -> Result<()> {
        self.change(&["ln", &path(old)?, &path(new)?])
    }
    pub fn symlink(&self, target: &str, link: impl AsRef<Path>) -> Result<()> {
        self.change(&["ln", "-s", "--", target, &path(link)?])
    }
    pub fn read_link(&self, name: impl AsRef<Path>) -> Result<String> {
        String::from_utf8(self.call(&["readlink", "-n", &path(name)?])?)
            .map_err(|_| Error::Protocol)
    }
    pub fn set_permissions(&self, name: impl AsRef<Path>, mode: u32) -> Result<()> {
        if mode > 0o7777 {
            return Err(Error::InvalidArgument);
        }
        self.change(&["chmod", &format!("{mode:o}"), &path(name)?])
    }
    pub fn set_times(
        &self,
        name: impl AsRef<Path>,
        accessed: SystemTime,
        modified: SystemTime,
    ) -> Result<()> {
        let target = path(name)?;
        self.metadata(&target)?;
        for (flag, time) in [("-a", accessed), ("-m", modified)] {
            let seconds = time
                .duration_since(UNIX_EPOCH)
                .map_err(|_| Error::InvalidArgument)?
                .as_secs();
            self.change(&["touch", "-c", flag, "-d", &format!("@{seconds}"), &target])?;
        }
        Ok(())
    }
    pub fn read_dir(&self, name: impl AsRef<Path>) -> Result<Vec<String>> {
        let bytes = self.call(&[
            "find",
            &path(name)?,
            "-mindepth",
            "1",
            "-maxdepth",
            "1",
            "-print0",
        ])?;
        let mut entries = Vec::new();
        for data in bytes.split(|b| *b == 0).filter(|s| !s.is_empty()) {
            let full = std::str::from_utf8(data).map_err(|_| Error::Protocol)?;
            entries.push(full.rsplit('/').next().ok_or(Error::Protocol)?.to_string());
        }
        entries.sort();
        Ok(entries)
    }
    pub fn metadata(&self, name: impl AsRef<Path>) -> Result<Metadata> {
        self.stat(&path(name)?, true)
    }
    pub fn symlink_metadata(&self, name: impl AsRef<Path>) -> Result<Metadata> {
        self.stat(&path(name)?, false)
    }
    fn stat(&self, name: &str, follow: bool) -> Result<Metadata> {
        let mut args = vec!["stat"];
        if follow {
            args.push("-L");
        }
        args.extend(["-c", "%f %s %u %g %Y %i %h", name]);
        let bytes = self.call(&args)?;
        let mut fields = std::str::from_utf8(&bytes)
            .map_err(|_| Error::Protocol)?
            .split_whitespace();
        let mut field = || fields.next().ok_or(Error::Protocol);
        Ok(Metadata {
            mode: u32::from_str_radix(field()?, 16).map_err(|_| Error::Protocol)?,
            len: field()?.parse().map_err(|_| Error::Protocol)?,
            uid: field()?.parse().map_err(|_| Error::Protocol)?,
            gid: field()?.parse().map_err(|_| Error::Protocol)?,
            modified: field()?.parse().map_err(|_| Error::Protocol)?,
            inode: field()?.parse().map_err(|_| Error::Protocol)?,
            links: field()?.parse().map_err(|_| Error::Protocol)?,
        })
    }
}
