//! Cooperative kernel checkpoints. Never deserialize an untrusted machine.
use crate::{Config, Error, Machine, Result, tasks::Task, vsock::Bus};
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::{self, SyncSender},
    },
    time::{Duration, Instant},
};

const PAGE: usize = 4096;
const FORMAT: &[u8] =
    b"rust-linux\0v2\0a0a4efd7c0d321fab7fb1d287659550586fc7aad0cd41c645fe0e3f090ba12ab";
const MAX_SETTINGS: usize = 1 << 20;
type Page = (u32, Box<[u8; PAGE]>);

#[derive(Default)]
pub(crate) struct Request {
    pub requested: AtomicBool,
    slot: Mutex<Option<SyncSender<Result<Snapshot>>>>,
}

impl Request {
    pub fn capture(&self, task: &Task, code: i32, free: i64, bits: i64) {
        let Ok(mut slot) = self.slot.lock() else {
            return;
        };
        let Some(tx) = slot.take() else { return };
        if code != 0 {
            let _ = tx.send(Err(Error::Guest(format!("snapshot refused ({code})"))));
            return;
        }
        let ram = &task.state.memory;
        let bitmap = ram.get(free as usize..).unwrap_or_default();
        let mut pages = Vec::new();
        for (index, page) in ram.as_chunks::<PAGE>().0.iter().enumerate() {
            let unused = free > 0
                && index < bits.max(0) as usize
                && bitmap
                    .get(index / 8)
                    .is_some_and(|byte| byte & (1 << (index % 8)) != 0);
            if !unused && page != &[0; PAGE] {
                pages.push((index as u32, Box::new(*page)));
            }
        }
        let _ = tx.send(Ok(Snapshot {
            ram: ram.len(),
            clock: task.monotonic_ns(),
            device: task.bus.params(),
            pages: pages.into(),
            settings: Arc::default(),
        }));
    }
}

impl Machine {
    pub fn snapshot(&self) -> Result<Snapshot> {
        if !self.config.mounts.is_empty() {
            return Err(Error::Configuration("cannot snapshot a mounted directory"));
        }
        let request = &self.bus().checkpoint;
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if self.bus().closed.load(Ordering::Acquire) {
                return Err(Error::Stopped);
            }
            let (tx, rx) = mpsc::sync_channel(1);
            {
                let mut slot = request.slot.lock().map_err(|_| Error::Stopped)?;
                if slot.is_some() {
                    return Err(Error::Guest("snapshot already pending".into()));
                }
                *slot = Some(tx);
                request.requested.store(true, Ordering::Release);
            }
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(Err(_)) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(60))
                }
                Ok(result) => {
                    let mut snapshot = result?;
                    let config = &self.config;
                    let settings = serde_json::to_vec(&serde_json::json!({
                        "image":config.image.as_ref().map(crate::Image::metadata),
                        "env":config.env,"dir":config.current_dir,"user":config.user,
                        "timeout":config.timeout,"limit":config.max_output_bytes,
                    }))
                    .map_err(|_| Error::Protocol)?;
                    if settings.len() > MAX_SETTINGS {
                        return Err(Error::Configuration("snapshot settings too large"));
                    }
                    snapshot.settings = settings.into();
                    return Ok(snapshot);
                }
                Err(_) => {
                    request.slot.lock().map_err(|_| Error::Stopped)?.take();
                    return Err(Error::Timeout);
                }
            }
        }
    }
}

/// The guest's RAM and monotonic clock. Files may contain credentials and
/// process memory. Restore only snapshots produced by a trusted caller.
#[derive(Clone)]
pub struct Snapshot {
    ram: usize,
    clock: u64,
    device: (u32, u32, u32),
    pages: Arc<[Page]>,
    settings: Arc<[u8]>,
}

impl Snapshot {
    pub fn memory_bytes(&self) -> usize {
        self.ram
    }
    pub fn restore(&self) -> Result<Machine> {
        let s = self.settings()?;
        let config = Config {
            timeout: serde_json::from_value(s["timeout"].clone()).map_err(|_| Error::Protocol)?,
            max_output_bytes: serde_json::from_value(s["limit"].clone())
                .map_err(|_| Error::Protocol)?,
            ..Default::default()
        };
        self.restore_with(config)
    }
    fn settings(&self) -> Result<serde_json::Value> {
        serde_json::from_slice(&self.settings).map_err(|_| Error::Protocol)
    }
    /// Overrides process defaults and limits. The root filesystem is already in RAM.
    pub fn restore_with(&self, mut config: Config) -> Result<Machine> {
        if !config.mounts.is_empty() {
            return Err(Error::Configuration("mounts cannot be restored"));
        }
        crate::program::validate(&config.programs)?;
        if config.image.is_some() {
            return Err(Error::Configuration(
                "cannot replace a snapshot's root filesystem",
            ));
        }
        let s = self.settings()?;
        if !s["image"].is_null() {
            config.image = Some(crate::Image::with_config(Vec::new(), &s["image"])?);
        }
        let mut env: std::collections::BTreeMap<String, String> =
            serde_json::from_value(s["env"].clone()).map_err(|_| Error::Protocol)?;
        env.append(&mut config.env);
        config.env = env;
        config.current_dir = config
            .current_dir
            .or_else(|| s["dir"].as_str().map(str::to_owned));
        config.user = config
            .user
            .or_else(|| s["user"].as_str().map(str::to_owned));
        config.memory_bytes = self.ram;
        Machine::start(config, Some(self.clone()))
    }
    pub(crate) fn load(&self, mem: &mut [u8], bus: &Bus) {
        mem.fill(0);
        for (index, page) in self.pages.iter() {
            let start = *index as usize * PAGE;
            mem[start..start + PAGE].copy_from_slice(page.as_slice());
        }
        bus.restore(self.device.0, self.device.1, self.device.2, self.clock);
    }
    pub fn write_to(&self, mut writer: impl Write) -> Result<()> {
        let mut sha = Sha256::new();
        let mut put = |data: &[u8]| {
            sha.update(data);
            writer.write_all(data)
        };
        put(FORMAT)?;
        put(&(self.ram as u32).to_le_bytes())?;
        put(&self.clock.to_le_bytes())?;
        for word in [
            self.device.0,
            self.device.1,
            self.device.2,
            self.pages.len() as u32,
        ] {
            put(&word.to_le_bytes())?;
        }
        put(&(self.settings.len() as u32).to_le_bytes())?;
        put(&self.settings)?;
        for (index, page) in self.pages.iter() {
            put(&index.to_le_bytes())?;
            put(page.as_slice())?;
        }
        writer.write_all(&sha.finalize())?;
        Ok(())
    }
    pub fn read_from(mut reader: impl Read) -> Result<Self> {
        let mut sha = Sha256::new();
        let mut get = |buf: &mut [u8]| -> Result<()> {
            reader.read_exact(buf)?;
            sha.update(buf);
            Ok(())
        };
        let mut header = [0; FORMAT.len()];
        get(&mut header)?;
        if header != FORMAT {
            return Err(Error::Protocol);
        }
        let mut raw = [0; 32];
        get(&mut raw)?;
        let word = |i| {
            Ok::<u32, Error>(u32::from_le_bytes(
                raw[i..i + 4].try_into().map_err(|_| Error::Protocol)?,
            ))
        };
        let ram = word(0)? as usize;
        let clock = u64::from_le_bytes(raw[4..12].try_into().map_err(|_| Error::Protocol)?);
        let device = (word(12)?, word(16)?, word(20)?);
        let count = word(24)? as usize;
        if !(32 << 20..=1024 << 20).contains(&ram)
            || !ram.is_multiple_of(65536)
            || count > ram / PAGE
            || device.0 < 3
            || device.0 > i32::MAX as u32
            || !(45..=i32::MAX as u32).contains(&device.1)
        {
            return Err(Error::Protocol);
        }
        let len = word(28)? as usize;
        if len > MAX_SETTINGS {
            return Err(Error::Protocol);
        }
        let mut settings = vec![0; len];
        get(&mut settings)?;
        let mut pages: Vec<Page> = Vec::new();
        for _ in 0..count {
            let mut key = [0; 4];
            get(&mut key)?;
            let index = u32::from_le_bytes(key);
            if index as usize >= ram / PAGE || pages.last().is_some_and(|(last, _)| *last >= index)
            {
                return Err(Error::Protocol);
            }
            let mut page = Box::new([0; PAGE]);
            get(page.as_mut_slice())?;
            pages.push((index, page));
        }
        let mut checksum = [0; 32];
        reader.read_exact(&mut checksum)?;
        if checksum != <[u8; 32]>::from(sha.finalize()) || reader.read(&mut [0])? != 0 {
            return Err(Error::Protocol);
        }
        Ok(Self {
            ram,
            clock,
            device,
            pages: pages.into(),
            settings: settings.into(),
        })
    }
}
