use super::{Error, Result, Value, json};
use crate::{Child, Config, Image, Machine, PublishedPort};
use std::{
    io::{Read, Write},
    net::{IpAddr, SocketAddr},
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread,
    time::{Duration, Instant},
};

#[derive(Default)]
struct State {
    child: Option<Child>,
    code: Option<u8>,
    log: Vec<u8>,
    ports: Vec<PublishedPort>,
    bindings: Value,
}

pub(super) struct Container {
    pub id: String,
    pub name: String,
    pub config: Value,
    pub vm: Machine,
    state: Mutex<State>,
    changed: Condvar,
}

pub(super) fn strings(value: &Value) -> Result<Vec<String>> {
    if value.is_null() {
        return Ok(Vec::new());
    }
    serde_json::from_value(value.clone()).map_err(|_| Error::InvalidArgument)
}

pub(super) fn configure(cmd: &mut crate::Command, options: &Value) -> Result<()> {
    if let Some(user) = options["User"].as_str().filter(|s| !s.is_empty()) {
        cmd.user(user);
    }
    if let Some(dir) = options["WorkingDir"].as_str().filter(|s| !s.is_empty()) {
        cmd.current_dir(dir);
    }
    for item in strings(&options["Env"])? {
        let (key, value) = item.split_once('=').ok_or(Error::InvalidArgument)?;
        cmd.env(key, value);
    }
    Ok(())
}

pub(super) fn frame(buf: &mut Vec<u8>, stream: u8, bytes: &[u8]) {
    buf.extend([stream, 0, 0, 0]);
    buf.extend((bytes.len() as u32).to_be_bytes());
    buf.extend(bytes);
}

impl Container {
    pub fn create(
        id: String,
        name: String,
        mut config: Value,
        mut image: Image,
    ) -> Result<Arc<Self>> {
        let host = &config["HostConfig"];
        if config["OpenStdin"] == true
            || config["Tty"] == true
            || host["Privileged"] == true
            || ["Binds", "Mounts", "Devices"]
                .iter()
                .any(|key| host[*key].as_array().is_some_and(|items| !items.is_empty()))
            || !matches!(
                host["NetworkMode"].as_str(),
                None | Some("" | "default" | "bridge" | "none")
            )
        {
            return Err(Error::Configuration(
                "only noninteractive, unprivileged containers with no external network or mounts are supported",
            ));
        }
        let mut settings = Config::default();
        if let Some(bytes) = host["Memory"].as_u64().filter(|n| *n > 0) {
            settings.memory_bytes = usize::try_from(bytes).map_err(|_| Error::InvalidArgument)?;
        }
        if !config["Entrypoint"].is_null() {
            image.entrypoint = strings(&config["Entrypoint"])?;
            image.cmd.clear();
        }
        if !config["Cmd"].is_null() {
            image.cmd = strings(&config["Cmd"])?;
        }
        config["Cmd"] = json!(image.cmd);
        config["Entrypoint"] = json!(image.entrypoint);
        if config["StopSignal"].as_str().is_none_or(str::is_empty) {
            config["StopSignal"] = json!(image.stop_signal);
        }
        settings.image = Some(image);
        let vm = Machine::boot(settings)?;
        Ok(Arc::new(Self {
            id,
            name,
            vm,
            config,
            state: Mutex::default(),
            changed: Condvar::new(),
        }))
    }
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|err| err.into_inner())
    }
    pub fn running(&self) -> bool {
        self.lock().child.is_some()
    }
    pub fn inspect(&self) -> Value {
        let state = self.lock();
        let running = state.child.is_some();
        let status = if running {
            "running"
        } else if state.code.is_some() {
            "exited"
        } else {
            "created"
        };
        let mut config = self.config.clone();
        let host = config["HostConfig"].take();
        json!({"Id":self.id,"Name":format!("/{}",self.name),"Names":[format!("/{}",self.name)],
            "Image":self.config["Image"],"Config":config,"HostConfig":host,"Platform":"linux",
            "State":{"Status":status,"Running":running,"ExitCode":state.code.unwrap_or(0),"Pid":state.child.as_ref().map_or(0,Child::id)},
            "NetworkSettings":{"Ports":state.bindings},"Mounts":[]})
    }
    fn publish(&self) -> Result<(Vec<PublishedPort>, Value)> {
        let mut ports = Vec::new();
        let mut bindings = self.config["HostConfig"]["PortBindings"].clone();
        if let Some(map) = bindings.as_object_mut() {
            for (key, addrs) in map {
                let port = key
                    .strip_suffix("/tcp")
                    .and_then(|p| p.parse().ok())
                    .ok_or(Error::InvalidArgument)?;
                for addr in addrs.as_array_mut().ok_or(Error::InvalidArgument)? {
                    let ip = addr["HostIp"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("127.0.0.1");
                    let host = addr["HostPort"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or("0");
                    let ip = ip.parse::<IpAddr>().map_err(|_| Error::InvalidArgument)?;
                    if !ip.is_loopback() {
                        return Err(Error::Configuration(
                            "only loopback publishing is supported",
                        ));
                    }
                    let bind =
                        SocketAddr::new(ip, host.parse().map_err(|_| Error::InvalidArgument)?);
                    let published = self.vm.publish_tcp(bind, port)?;
                    *addr = json!({"HostIp":ip.to_string(),"HostPort":published.local_addr().port().to_string()});
                    ports.push(published);
                }
            }
        }
        Ok((ports, bindings))
    }
    pub fn start(self: &Arc<Self>) -> Result<()> {
        let mut state = self.lock();
        if state.child.is_some() {
            return Err(Error::Configuration("already running"));
        }
        let mut cmd = self.vm.entrypoint([] as [&str; 0])?;
        configure(&mut cmd, &self.config)?;
        let (ports, bindings) = self.publish()?;
        let mut child = cmd.spawn()?;
        child.stdin.take();
        let stdout = child.stdout.take().ok_or(Error::Stopped)?;
        let stderr = child.stderr.take().ok_or(Error::Stopped)?;
        let container = self.clone();
        thread::Builder::new()
            .name("docker-wait".into())
            .spawn(move || {
                thread::scope(|s| {
                    s.spawn(|| container.collect(stdout, 1));
                    container.collect(stderr, 2);
                });
                let mut state = container.lock();
                let code = state
                    .child
                    .take()
                    .and_then(|mut c| c.wait().ok())
                    .map_or(125, |status| status.exit_code);
                state.ports.clear();
                state.code = Some(code);
                container.changed.notify_all();
            })?;
        state.ports = ports;
        state.bindings = bindings;
        state.child = Some(child);
        state.code = None;
        state.log.clear();
        self.changed.notify_all();
        Ok(())
    }
    fn collect(&self, mut pipe: crate::ChildOutput, stream: u8) {
        let mut buf = [0; 8192];
        while let Ok(n) = pipe.read(&mut buf) {
            if n == 0 {
                break;
            }
            let mut state = self.lock();
            if state.log.len() + n + 8 <= 20 << 20 {
                frame(&mut state.log, stream, &buf[..n]);
            }
            self.changed.notify_all();
        }
    }
    pub fn attach(&self, mut output: impl Write) -> Result<()> {
        let mut sent = 0;
        loop {
            let mut state = self.lock();
            while state.log.len() <= sent && state.code.is_none() {
                state = self.changed.wait(state).map_err(|_| Error::Stopped)?;
            }
            let data = state.log.get(sent..).ok_or(Error::Stopped)?.to_vec();
            let done = state.code.is_some();
            drop(state);
            output.write_all(&data)?;
            output.flush()?;
            if done {
                return Ok(());
            }
            sent += data.len();
        }
    }
    pub fn logs(&self) -> Vec<u8> {
        self.lock().log.clone()
    }
    pub fn wait(&self) -> Result<u8> {
        let mut state = self.lock();
        loop {
            if let Some(code) = state.code {
                return Ok(code);
            }
            state = self.changed.wait(state).map_err(|_| Error::Stopped)?;
        }
    }
    pub fn signal(&self, signal: &str) -> Result<()> {
        self.lock()
            .child
            .as_ref()
            .ok_or(Error::Configuration("container is not running"))?
            .signal(signal)
    }
    pub fn stop(&self, grace: Duration) -> Result<()> {
        if !self.running() {
            return Ok(());
        }
        self.signal(
            self.config["StopSignal"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("TERM"),
        )?;
        let start = Instant::now();
        let mut state = self.lock();
        while state.child.is_some() {
            let Some(left) = grace.checked_sub(start.elapsed()) else {
                break;
            };
            state = self
                .changed
                .wait_timeout(state, left)
                .map_err(|_| Error::Stopped)?
                .0;
        }
        if let Some(child) = state.child.as_ref() {
            child.kill()?;
        }
        drop(state);
        self.wait()?;
        Ok(())
    }
    pub fn close(&self) {
        self.vm.close();
        let mut state = self.lock();
        state.code.get_or_insert(137);
        self.changed.notify_all();
    }
}
