//! kwtty v1 sessions on the guest's virtio-vsock port 1022.
use crate::{Config, Error, Machine, Output, Result, vsock::Stream};
use std::{
    collections::BTreeMap,
    io::{self, Read, Write},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, Sender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const OPEN: u8 = 1;
const DATA: u8 = 2;
const RESIZE: u8 = 3;
const EXIT: u8 = 4;
const ERROR: u8 = 5;
const SIGNAL: u8 = 6;
const EOF: u8 = 7;
const STDERR: u8 = 8;

fn option(buf: &mut Vec<u8>, tag: u8, value: &[u8]) -> Result<()> {
    let len = u16::try_from(value.len()).map_err(|_| Error::InvalidArgument)?;
    if buf.len() + 3 + value.len() > u16::MAX as usize {
        return Err(Error::InvalidArgument);
    }
    buf.push(tag);
    buf.extend(len.to_le_bytes());
    buf.extend(value);
    Ok(())
}

fn text(buf: &mut Vec<u8>, tag: u8, value: &str) -> Result<()> {
    if value.contains('\0') {
        return Err(Error::InvalidArgument);
    }
    option(buf, tag, value.as_bytes())
}

fn send(stream: &mut Stream, kind: u8, data: &[u8]) -> io::Result<()> {
    let len = u16::try_from(data.len()).map_err(|_| io::ErrorKind::InvalidInput)?;
    let mut frame = Vec::with_capacity(4 + data.len());
    frame.extend([kind, u8::from(kind == SIGNAL)]);
    frame.extend(len.to_le_bytes());
    frame.extend(data);
    stream.write_all(&frame)
}

fn receive(stream: &mut Stream) -> Result<(u8, Vec<u8>)> {
    let mut header = [0; 4];
    stream.read_exact(&mut header)?;
    let mut data = vec![0; u16::from_le_bytes([header[2], header[3]]) as usize];
    stream.read_exact(&mut data)?;
    match header[0] {
        ERROR => Err(Error::Guest(String::from_utf8_lossy(&data).into_owned())),
        OPEN | DATA | STDERR | EXIT => Ok((header[0], data)),
        _ if header[1] & 1 != 0 => Err(Error::Protocol),
        _ => Ok((header[0], data)),
    }
}

fn open(vm: &Machine, payload: &[u8], end: Instant) -> Result<(Stream, u32, u32)> {
    let mut stream = vm.bus().connect(end)?;
    send(&mut stream, OPEN, payload)?;
    let (kind, reply) = receive(&mut stream)?;
    if kind != OPEN || reply.len() < 14 || reply[..2] != 1u16.to_le_bytes() {
        return Err(Error::Protocol);
    }
    let word = |i| {
        Ok::<u32, Error>(u32::from_le_bytes(
            reply[i..i + 4].try_into().map_err(|_| Error::Protocol)?,
        ))
    };
    Ok((stream, word(6)?, word(2)?))
}

pub(crate) fn tcp(vm: &Machine, port: u16, end: Instant) -> Result<Stream> {
    let mut payload = vec![1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    option(&mut payload, 134, &port.to_le_bytes())?;
    let (mut stream, _, features) = open(vm, &payload, end)?;
    if features & 2 == 0 {
        return Err(Error::Protocol);
    }
    stream.deadline = None;
    Ok(stream)
}

#[derive(Debug, Clone)]
pub struct Terminal {
    pub rows: u16,
    pub cols: u16,
    pub term: String,
}

impl Default for Terminal {
    fn default() -> Self {
        Self {
            rows: 24,
            cols: 80,
            term: "xterm-256color".into(),
        }
    }
}

/// Like std::process::Command, arguments are literal. Use sh -c explicitly
/// to run a shell. Command::new boots a fresh VM for each invocation.
#[derive(Clone)]
pub struct Command {
    vm: Option<Machine>,
    argv: Vec<String>,
    env: BTreeMap<String, String>,
    dir: Option<String>,
    user: Option<String>,
    terminal: Option<Terminal>,
    input: Option<Vec<u8>>,
    verbose: bool,
    timeout: Option<Duration>,
    limit: usize,
}

impl Command {
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            vm: None,
            argv: vec![program.into()],
            env: BTreeMap::new(),
            dir: None,
            user: None,
            terminal: None,
            input: None,
            verbose: false,
            timeout: Some(Duration::from_secs(90)),
            limit: 16 << 20,
        }
    }
    pub(crate) fn in_machine(vm: Machine, program: String) -> Self {
        let c = &vm.config;
        Self {
            env: c.env.clone(),
            dir: c.current_dir.clone(),
            user: c.user.clone(),
            timeout: c.timeout,
            limit: c.max_output_bytes,
            vm: Some(vm),
            ..Self::new(program)
        }
    }
    pub fn arg(&mut self, arg: impl Into<String>) -> &mut Self {
        self.argv.push(arg.into());
        self
    }
    pub fn args(&mut self, args: impl IntoIterator<Item = impl Into<String>>) -> &mut Self {
        self.argv.extend(args.into_iter().map(Into::into));
        self
    }
    pub fn env(&mut self, key: impl Into<String>, value: impl Into<String>) -> &mut Self {
        self.env.insert(key.into(), value.into());
        self
    }
    pub fn envs(
        &mut self,
        vars: impl IntoIterator<Item = (impl Into<String>, impl Into<String>)>,
    ) -> &mut Self {
        for (key, value) in vars {
            self.env(key, value);
        }
        self
    }
    pub fn current_dir(&mut self, path: impl Into<String>) -> &mut Self {
        self.dir = Some(path.into());
        self
    }
    pub fn user(&mut self, user: impl Into<String>) -> &mut Self {
        self.user = Some(user.into());
        self
    }
    pub fn terminal(&mut self, terminal: Terminal) -> &mut Self {
        self.terminal = Some(terminal);
        self
    }
    pub fn stdin(&mut self, bytes: impl Into<Vec<u8>>) -> &mut Self {
        self.input = Some(bytes.into());
        self
    }
    pub fn timeout(&mut self, timeout: Duration) -> &mut Self {
        self.timeout = Some(timeout);
        self
    }
    pub fn max_output_bytes(&mut self, max: usize) -> &mut Self {
        self.limit = max;
        self
    }
    pub fn boot_log(&mut self, enabled: bool) -> &mut Self {
        self.verbose = enabled;
        self
    }

    fn payload(&self) -> Result<Vec<u8>> {
        if self.argv[0].is_empty() {
            return Err(Error::InvalidArgument);
        }
        let mut buf = vec![1, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        if let Some(term) = &self.terminal {
            buf[2..4].copy_from_slice(&term.rows.to_le_bytes());
            buf[4..6].copy_from_slice(&term.cols.to_le_bytes());
            text(&mut buf, 1, &term.term)?;
        }
        let image = self.vm.as_ref().is_some_and(|vm| vm.config.image.is_some());
        if image {
            text(&mut buf, 131, crate::image::EXEC)?;
            text(&mut buf, 131, self.user.as_deref().unwrap_or(""))?;
            text(&mut buf, 131, self.dir.as_deref().unwrap_or("/"))?;
            text(&mut buf, 131, &self.env.len().to_string())?;
        }
        for (k, v) in &self.env {
            if k.is_empty() || k.contains('=') {
                return Err(Error::InvalidArgument);
            }
            text(&mut buf, if image { 131 } else { 2 }, &format!("{k}={v}"))?;
        }
        for arg in &self.argv {
            text(&mut buf, 131, arg)?;
        }
        if !image && let Some(dir) = &self.dir {
            text(&mut buf, 132, dir)?;
        }
        if self.terminal.is_none() {
            option(&mut buf, 133, &[])?;
        }
        let user = if image {
            "root"
        } else {
            self.user.as_deref().unwrap_or("")
        };
        if user.contains([':', '\n']) {
            return Err(Error::InvalidArgument);
        }
        text(
            &mut buf,
            if matches!(user, "" | "root" | "0") {
                7
            } else {
                135
            },
            user,
        )?;
        Ok(buf)
    }

    pub fn spawn(&self) -> Result<Child> {
        self.start(false)
    }
    pub fn output(&self) -> Result<Output> {
        self.start(false)?.wait_with_output()
    }
    pub fn status(&self) -> Result<ExitStatus> {
        self.spawn()?.wait()
    }
    pub fn combined_output(&self) -> Result<Output> {
        self.start(true)?.wait_with_output()
    }

    fn start(&self, combine: bool) -> Result<Child> {
        let payload = self.payload()?;
        let vm = match self.vm.clone() {
            Some(vm) => vm,
            None => Machine::boot(Config {
                boot_log: self.verbose,
                ..Default::default()
            })?,
        };
        let deadline = self
            .timeout
            .map(|t| Instant::now().checked_add(t).ok_or(Error::InvalidArgument))
            .transpose()?;
        let (mut stream, pid, _) = open(
            &vm,
            &payload,
            deadline.unwrap_or_else(|| Instant::now() + Duration::from_secs(30)),
        )
        .map_err(timeout)?;
        stream.deadline = deadline;
        let writer = Writer(Arc::new(Mutex::new(stream.clone())));
        let control = stream.clone();
        let (tx, stdout) = pipe();
        let (err, stderr) = pipe();
        let err = if combine { tx.clone() } else { err };
        let limit = self.limit;
        let reader = thread::Builder::new()
            .name("guest-output".into())
            .spawn(move || {
                let result = collect(&mut stream, tx, err, limit);
                // Wake a writer blocked on flow control even on a normal early exit.
                stream.abort();
                result.map_err(timeout)
            })?;
        let mut child = Child {
            _vm: vm,
            control,
            writer: writer.clone(),
            pid,
            terminal: self.terminal.is_some(),
            stdin: Some(ChildStdin(writer)),
            stdout: Some(stdout),
            stderr: Some(stderr),
            reader: Some(reader),
            feeder: None,
            status: None,
        };
        if let Some(bytes) = self.input.clone() {
            let mut stdin = child.stdin.take().ok_or(Error::Stopped)?;
            child.feeder = Some(
                thread::Builder::new()
                    .name("guest-input".into())
                    .spawn(move || stdin.write_all(&bytes))?,
            );
        }
        Ok(child)
    }
}

fn timeout(e: Error) -> Error {
    match e {
        Error::Io(ref source) if source.kind() == io::ErrorKind::TimedOut => Error::Timeout,
        other => other,
    }
}

fn collect(
    stream: &mut Stream,
    stdout: Sender<Vec<u8>>,
    stderr: Sender<Vec<u8>>,
    limit: usize,
) -> Result<ExitStatus> {
    let mut remaining = limit;
    loop {
        if stream.deadline.is_some_and(|end| end <= Instant::now()) {
            return Err(Error::Timeout);
        }
        let (kind, data) = receive(stream)?;
        match kind {
            DATA | STDERR => {
                remaining = remaining
                    .checked_sub(data.len())
                    .ok_or(Error::OutputLimit(limit))?;
                let target = if kind == DATA { &stdout } else { &stderr };
                let _ = target.send(data);
            }
            EXIT => {
                return match data.as_slice() {
                    [0, code, ..] => Ok(ExitStatus {
                        exit_code: *code,
                        signal: None,
                    }),
                    [1, sig, ..] => Ok(ExitStatus {
                        exit_code: 128u8.saturating_add(*sig),
                        signal: Some(*sig),
                    }),
                    _ => Err(Error::Protocol),
                };
            }
            _ => (),
        }
    }
}

#[derive(Clone)]
struct Writer(Arc<Mutex<Stream>>);
impl Writer {
    fn frame(&self, kind: u8, bytes: &[u8]) -> io::Result<()> {
        send(
            &mut *self
                .0
                .lock()
                .map_err(|_| io::Error::other("guest writer poisoned"))?,
            kind,
            bytes,
        )
    }
}

pub struct ChildStdin(Writer);
impl Write for ChildStdin {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = bytes.len().min(4096);
        if n > 0 {
            self.0.frame(DATA, &bytes[..n])?;
        }
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl Drop for ChildStdin {
    fn drop(&mut self) {
        let _ = self.0.frame(EOF, &[]);
    }
}

pub struct ChildOutput {
    rx: Receiver<Vec<u8>>,
    chunk: io::Cursor<Vec<u8>>,
}
fn pipe() -> (Sender<Vec<u8>>, ChildOutput) {
    let (tx, rx) = mpsc::channel();
    (
        tx,
        ChildOutput {
            rx,
            chunk: io::Cursor::default(),
        },
    )
}

impl Read for ChildOutput {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            let n = self.chunk.read(buf)?;
            if n > 0 {
                return Ok(n);
            }
            let Ok(next) = self.rx.recv() else {
                return Ok(0);
            };
            self.chunk = io::Cursor::new(next);
        }
    }
}

impl ChildOutput {
    /// Wait for a byte sequence without consuming any of the unread output.
    pub fn wait_for(&mut self, needle: impl AsRef<[u8]>, timeout: Duration) -> Result<()> {
        let needle = needle.as_ref();
        if needle.is_empty() {
            return Err(Error::InvalidArgument);
        }
        let start = Instant::now();
        let mut offset = self.chunk.position() as usize;
        loop {
            let bytes = self.chunk.get_ref();
            if bytes[offset..].windows(needle.len()).any(|w| w == needle) {
                return Ok(());
            }
            offset = offset.max(bytes.len().saturating_sub(needle.len() - 1));
            let left = timeout.checked_sub(start.elapsed()).ok_or(Error::Timeout)?;
            let next = self.rx.recv_timeout(left).map_err(|err| match err {
                mpsc::RecvTimeoutError::Timeout => Error::Timeout,
                mpsc::RecvTimeoutError::Disconnected => Error::Stopped,
            })?;
            self.chunk.get_mut().extend(next);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ExitStatus {
    pub exit_code: u8,
    pub signal: Option<u8>,
}
impl ExitStatus {
    pub fn success(self) -> bool {
        self.exit_code == 0 && self.signal.is_none()
    }
}

/// A running guest process. Take handles to use them with std::io.
/// Dropping an unwaited child closes its guest session.
pub struct Child {
    _vm: Machine,
    pid: u32,
    writer: Writer,
    control: Stream,
    terminal: bool,
    pub stdin: Option<ChildStdin>,
    pub stdout: Option<ChildOutput>,
    pub stderr: Option<ChildOutput>,
    reader: Option<JoinHandle<Result<ExitStatus>>>,
    feeder: Option<JoinHandle<io::Result<()>>>,
    status: Option<ExitStatus>,
}

impl Child {
    pub fn id(&self) -> u32 {
        self.pid
    }
    pub fn signal(&self, name: &str) -> Result<()> {
        let name = name.strip_prefix("SIG").unwrap_or(name);
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
        {
            return Err(Error::InvalidArgument);
        }
        self.writer.frame(SIGNAL, name.as_bytes())?;
        Ok(())
    }
    pub fn kill(&self) -> Result<()> {
        self.signal("KILL")
    }
    pub fn resize(&self, rows: u16, cols: u16) -> Result<()> {
        if !self.terminal {
            return Err(Error::InvalidArgument);
        }
        let mut bytes = [0; 8];
        bytes[..2].copy_from_slice(&rows.to_le_bytes());
        bytes[2..4].copy_from_slice(&cols.to_le_bytes());
        self.writer.frame(RESIZE, &bytes)?;
        Ok(())
    }
    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>> {
        if self.reader.as_ref().is_some_and(|r| !r.is_finished()) {
            return Ok(None);
        }
        self.wait().map(Some)
    }
    pub fn stop(&mut self, grace: Duration) -> Result<ExitStatus> {
        if let Some(status) = self.try_wait()? {
            return Ok(status);
        }
        let signal = self
            ._vm
            .config
            .image
            .as_ref()
            .and_then(|image| image.stop_signal.as_deref())
            .filter(|s| !s.is_empty())
            .unwrap_or("TERM");
        self.signal(signal)?;
        let start = Instant::now();
        while start.elapsed() < grace {
            if let Some(status) = self.try_wait()? {
                return Ok(status);
            }
            thread::sleep(Duration::from_millis(5));
        }
        self.kill()?;
        self.wait()
    }
    pub fn wait(&mut self) -> Result<ExitStatus> {
        if let Some(status) = self.status {
            return Ok(status);
        }
        self.stdin.take();
        let result = self
            .reader
            .take()
            .ok_or(Error::Stopped)?
            .join()
            .map_err(|_| Error::Stopped)?;
        if let Some(feeder) = self.feeder.take() {
            let _ = feeder.join();
        }
        let status = result?;
        self.status = Some(status);
        Ok(status)
    }
    pub fn wait_with_output(mut self) -> Result<Output> {
        let status = self.wait()?;
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        if let Some(mut pipe) = self.stdout.take() {
            pipe.read_to_end(&mut stdout)?;
        }
        if let Some(mut pipe) = self.stderr.take() {
            pipe.read_to_end(&mut stderr)?;
        }
        Ok(Output {
            exit_code: status.exit_code,
            signal: status.signal,
            stdout,
            stderr,
        })
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        if self.reader.is_some() {
            self.control.abort();
        }
    }
}
