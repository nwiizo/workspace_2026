use crate::{Command, Error, Output, Result, tasks, vsock::Bus};
use std::{
    collections::BTreeMap,
    sync::Arc,
    thread::{self, JoinHandle},
    time::Duration,
};

/// Defaults for each command, overridable per invocation.
#[derive(Clone, Debug)]
pub struct Config {
    pub image: Option<crate::Image>,
    pub randomize_addresses: bool,
    pub programs: Vec<crate::Program>,
    pub mounts: Vec<crate::Mount>,
    pub max_programs: usize,
    pub memory_bytes: usize,
    pub boot_log: bool,
    pub boot_timeout: Duration,
    pub timeout: Option<Duration>,
    pub max_output_bytes: usize,
    pub env: BTreeMap<String, String>,
    pub current_dir: Option<String>,
    pub user: Option<String>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            memory_bytes: 128 << 20,
            image: None,
            randomize_addresses: false,
            programs: Vec::new(),
            mounts: Vec::new(),
            max_programs: 16,
            boot_log: false,
            boot_timeout: Duration::from_secs(60),
            timeout: None,
            max_output_bytes: 16 << 20,
            env: BTreeMap::new(),
            current_dir: None,
            user: None,
        }
    }
}

struct Runtime {
    bus: Arc<Bus>,
    kernel: Option<JoinHandle<Result<()>>>,
}

impl Drop for Runtime {
    fn drop(&mut self) {
        self.bus.close();
        if let Some(kernel) = self.kernel.take() {
            let _ = kernel.join();
        }
    }
}

/// A clone shares the same running kernel. Dropping the last owner stops it.
///
/// ```
/// use rust_linux_native::Machine;
/// let vm = Machine::new()?;
/// vm.exec("sh", ["-c", "echo ready >/tmp/state"])?;
/// assert_eq!(vm.command("cat").arg("/tmp/state").output()?.stdout, b"ready\n");
/// # Ok::<(), rust_linux_native::Error>(())
/// ```
#[derive(Clone)]
pub struct Machine {
    inner: Arc<Runtime>,
    pub(crate) config: Arc<Config>,
}

impl Machine {
    pub fn new() -> Result<Self> {
        Self::boot(Config::default())
    }
    pub fn boot(mut config: Config) -> Result<Self> {
        crate::program::validate(&config.programs)?;
        crate::mount::validate(&config.mounts)?;
        if !config.programs.is_empty() && config.mounts.iter().any(crate::Mount::covers_programs) {
            return Err(Error::Configuration(
                "mount overlaps /usr/bin guest programs",
            ));
        }
        let mut vm = Self::start(
            Config {
                memory_bytes: config.memory_bytes,
                boot_log: config.boot_log,
                boot_timeout: config.boot_timeout,
                randomize_addresses: config.randomize_addresses,
                mounts: config.mounts.clone(),
                programs: config.programs.clone(),
                max_programs: config.max_programs,
                ..Config::default()
            },
            None,
        )?;
        if let Some(image) = config.image.take() {
            image.install(&vm)?;
            image.defaults(&mut config);
            config.image = Some(image);
        }
        let prefix = if config.image.is_some() {
            crate::image::ROOT
        } else {
            ""
        };
        for (index, mount) in config.mounts.iter().enumerate() {
            mount.install(&vm, index, prefix)?;
        }
        Arc::make_mut(&mut vm.config).image = config.image.clone();
        for program in &config.programs {
            program.install(&vm)?;
        }
        vm.config = Arc::new(config);
        Ok(vm)
    }
    pub(crate) fn start(config: Config, snapshot: Option<crate::Snapshot>) -> Result<Self> {
        if !(32 << 20..=1024 << 20).contains(&config.memory_bytes)
            || !config.memory_bytes.is_multiple_of(65536)
        {
            return Err(Error::Configuration(
                "RAM must be 32..=1024 MiB and aligned to 64 KiB",
            ));
        }
        let bus = Arc::new(Bus::new(&config));
        let cpu = bus.clone();
        let ram = config.memory_bytes;
        let verbose = config.boot_log;
        let kernel = thread::Builder::new()
            .name("rust-linux".into())
            .spawn(move || {
                let result = tasks::boot(cpu.clone(), ram, verbose, snapshot);
                cpu.close();
                result
            })?;
        let mut runtime = Runtime {
            bus,
            kernel: Some(kernel),
        };
        let deadline = std::time::Instant::now()
            .checked_add(config.boot_timeout)
            .ok_or(Error::Timeout)?;
        if let Err(e) = runtime.bus.connect(deadline) {
            runtime.bus.close();
            if let Some(kernel) = runtime.kernel.take() {
                kernel.join().map_err(|_| Error::Stopped)??;
            }
            return Err(e.into());
        }
        Ok(Self {
            inner: Arc::new(runtime),
            config: Arc::new(config),
        })
    }

    pub fn close(&self) {
        self.inner.bus.close();
    }
    pub(crate) fn bus(&self) -> &Arc<Bus> {
        &self.inner.bus
    }
    pub fn command(&self, program: impl Into<String>) -> Command {
        Command::in_machine(self.clone(), program.into())
    }
    pub fn exec(
        &self,
        program: impl Into<String>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Result<Output> {
        self.command(program).args(args).output()
    }
}
