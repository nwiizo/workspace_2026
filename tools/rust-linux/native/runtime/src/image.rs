//! Images are assembled in memory. No untrusted tar entry is ever extracted
//! to the host filesystem.
mod layers;
mod registry;
use crate::{Command, Config, Error, Machine, Result};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    io::{Read, Write},
    sync::Arc,
    time::{Duration, Instant},
};

const MAGIC: &[u8] = b"rust-linux-image\x01";
const MAX_BYTES: usize = 256 * 1024 * 1024;
pub(crate) const ROOT: &str = "/mnt/image";
pub(crate) const EXEC: &str = "/run/rust-linux-exec";

#[derive(Clone, Default)]
pub struct Image {
    root: Arc<[u8]>,
    pub entrypoint: Vec<String>,
    pub cmd: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub work_dir: String,
    pub user: String,
    pub stop_signal: Option<String>,
    pub healthcheck: Vec<String>,
    pub exposed_ports: Vec<String>,
    pub volumes: Vec<String>,
}
impl std::fmt::Debug for Image {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Image")
            .field("rootfs_bytes", &self.root.len())
            .finish_non_exhaustive()
    }
}

fn invalid(msg: &str) -> Error {
    Error::Guest(format!("image: {msg}"))
}

fn bounded(reader: impl Read, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(invalid("size limit exceeded"));
    }
    Ok(bytes)
}

fn parse(bytes: &[u8]) -> Result<Value> {
    serde_json::from_slice(bytes).map_err(|_| invalid("invalid JSON"))
}

fn strings(v: &Value) -> Result<Vec<String>> {
    if v.is_null() {
        return Ok(Vec::new());
    }
    v.as_array()
        .ok_or_else(|| invalid("expected array"))?
        .iter()
        .map(|s| {
            s.as_str()
                .map(str::to_owned)
                .ok_or_else(|| invalid("expected string"))
        })
        .collect()
}

impl Image {
    pub(crate) fn with_config(root: Vec<u8>, config: &Value) -> Result<Self> {
        if config["architecture"] != "arm64" || config["os"] != "linux" {
            return Err(invalid("expected linux/arm64"));
        }
        let c = &config["config"];
        let mut env = BTreeMap::new();
        for item in strings(&c["Env"])? {
            if let Some((name, value)) = item.split_once('=') {
                env.insert(name.into(), value.into());
            }
        }
        let keys = |v: &Value| {
            v.as_object()
                .map(|m| m.keys().cloned().collect())
                .unwrap_or_default()
        };
        Ok(Self {
            root: root.into(),
            entrypoint: strings(&c["Entrypoint"])?,
            cmd: strings(&c["Cmd"])?,
            env,
            user: c["User"].as_str().unwrap_or_default().into(),
            work_dir: c["WorkingDir"].as_str().unwrap_or_default().into(),
            stop_signal: c["StopSignal"].as_str().map(str::to_owned),
            healthcheck: strings(&c["Healthcheck"]["Test"])?,
            exposed_ports: keys(&c["ExposedPorts"]),
            volumes: keys(&c["Volumes"]),
        })
    }

    /// Accept a flattened linux/arm64 rootfs, such as the prepare example's tar.
    pub fn from_tar(reader: impl Read) -> Result<Self> {
        let root = bounded(reader, MAX_BYTES)?;
        let mut entries = tar::Archive::new(&root[..]);
        if entries.entries()?.next().transpose()?.is_none() {
            return Err(invalid("empty root filesystem"));
        }
        Ok(Self {
            root: root.into(),
            ..Default::default()
        })
    }

    pub(crate) fn metadata(&self) -> Value {
        let map = |names: &[String]| {
            names
                .iter()
                .map(|s| (s.clone(), json!({})))
                .collect::<BTreeMap<_, _>>()
        };
        json!({"architecture":"arm64","os":"linux","config":{
            "Entrypoint":self.entrypoint, "Cmd":self.cmd,
            "Env":self.env.iter().map(|(k,v)|format!("{k}={v}")).collect::<Vec<_>>(),
            "User":self.user,"WorkingDir":self.work_dir,"StopSignal":self.stop_signal,
            "Healthcheck":{"Test":self.healthcheck},"ExposedPorts":map(&self.exposed_ports),"Volumes":map(&self.volumes)
        }})
    }

    /// Write rust-linux's portable image format (metadata and a rootfs archive).
    pub fn write_to(&self, mut out: impl Write) -> Result<()> {
        if self.root.is_empty() || self.root.len() > MAX_BYTES {
            return Err(invalid("invalid root filesystem size"));
        }
        let config = self.metadata().to_string();
        if config.len() > 1 << 20 {
            return Err(invalid("metadata too large"));
        }
        let mut hash = Sha256::new();
        for slice in [
            MAGIC,
            &(config.len() as u32).to_le_bytes(),
            config.as_bytes(),
            &self.root,
        ] {
            hash.update(slice);
            out.write_all(slice)?;
        }
        out.write_all(&hash.finalize())?;
        Ok(())
    }

    pub fn read(reader: impl Read) -> Result<Self> {
        let data = bounded(reader, MAX_BYTES + (1 << 20) + 128)?;
        if !data.starts_with(MAGIC) || data.len() < MAGIC.len() + 36 {
            return Err(invalid("invalid image header"));
        }
        let (body, checksum) = data.split_at(data.len() - 32);
        if &Sha256::digest(body)[..] != checksum {
            return Err(invalid("checksum mismatch"));
        }
        let tail = &body[MAGIC.len()..];
        let len = u32::from_le_bytes(tail[..4].try_into().map_err(|_| Error::Protocol)?) as usize;
        let (config, root) = tail[4..].split_at_checked(len).ok_or(Error::Protocol)?;
        if len > 1 << 20 || root.is_empty() || root.len() > MAX_BYTES {
            return Err(invalid("invalid size"));
        }
        Self::with_config(root.to_vec(), &parse(config)?)
    }

    pub(crate) fn install(&self, vm: &Machine) -> Result<()> {
        vm.copy_to(ROOT, &self.root[..])?;
        vm.fs()
            .write(EXEC, include_bytes!(concat!(env!("OUT_DIR"), "/init-exec")))?;
        vm.fs().set_permissions(EXEC, 0o755)?;
        let setup = vm.exec(
            "sh",
            [
                "-c",
                r#"set -e
cd /mnt/image
mkdir -p proc sys dev
mount -t proc proc proc
mount -t sysfs sysfs sys
mount -o bind /dev dev
mkdir -p .rust-linux
cp /bin/busybox .rust-linux/busybox"#,
            ],
        )?;
        if !setup.success() {
            return Err(invalid(&setup.stderr_lossy()));
        }
        Ok(())
    }

    pub(crate) fn defaults(&self, config: &mut Config) {
        for (key, value) in &self.env {
            config
                .env
                .entry(key.clone())
                .or_insert_with(|| value.clone());
        }
        config.env.entry("PATH".into()).or_insert_with(|| {
            "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into()
        });
        config.user.get_or_insert_with(|| self.user.clone());
        config
            .current_dir
            .get_or_insert_with(|| self.work_dir.clone());
    }
}

impl Machine {
    /// Use image ENTRYPOINT, replacing CMD only when arguments are supplied.
    pub fn entrypoint(&self, args: impl IntoIterator<Item = impl Into<String>>) -> Result<Command> {
        let image = self
            .config
            .image
            .as_ref()
            .ok_or(Error::Configuration("no image"))?;
        let mut argv = image.entrypoint.clone();
        let mut args = args.into_iter().map(Into::into).peekable();
        if args.peek().is_some() {
            argv.extend(args);
        } else {
            argv.extend_from_slice(&image.cmd);
        }
        let mut args = argv.into_iter();
        let mut cmd = self.command(
            args.next()
                .ok_or(Error::Configuration("no entrypoint or CMD"))?,
        );
        cmd.args(args);
        Ok(cmd)
    }

    pub fn wait_healthy(&self, timeout: Duration) -> Result<()> {
        let image = self
            .config
            .image
            .as_ref()
            .ok_or(Error::Configuration("no image"))?;
        let get = |i| {
            image
                .healthcheck
                .get(i)
                .map(String::as_str)
                .ok_or(Error::Configuration("missing healthcheck"))
        };
        let mut command = match get(0)? {
            "CMD" => {
                let mut cmd = self.command(get(1)?);
                cmd.args(image.healthcheck.iter().skip(2).cloned());
                cmd
            }
            "CMD-SHELL" => {
                let mut cmd = self.command("/bin/sh");
                cmd.args(["-c", get(1)?]);
                cmd
            }
            _ => return Err(Error::Configuration("no supported image healthcheck")),
        };
        let start = Instant::now();
        while let Some(left) = timeout.checked_sub(start.elapsed()) {
            if command.timeout(left).status()?.success() {
                return Ok(());
            }
            std::thread::sleep(left.min(Duration::from_millis(100)));
        }
        Err(Error::Timeout)
    }
}
