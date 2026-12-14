//! A Rust callback is an explicit host capability. All metadata about the
//! caller is supplied by the guest and must be treated as untrusted.
use crate::{Error, Machine, Result, vsock::Stream, wire};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::{self, Read, Write},
    sync::Arc,
};

type Handler = dyn Fn(&mut Process) -> io::Result<u8> + Send + Sync;

/// A named command in /usr/bin. Only the registered callback runs on the host.
#[derive(Clone)]
pub struct Program {
    name: String,
    handler: Arc<Handler>,
}

impl std::fmt::Debug for Program {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("Program").field(&self.name).finish()
    }
}

impl Program {
    pub fn new(
        name: impl Into<String>,
        handler: impl Fn(&mut Process) -> io::Result<u8> + Send + Sync + 'static,
    ) -> Result<Self> {
        let name = name.into();
        if matches!(name.as_str(), "" | "." | ".." | "rust-linux-exec")
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        {
            return Err(Error::InvalidArgument);
        }
        Ok(Self {
            name,
            handler: Arc::new(handler),
        })
    }

    pub(crate) fn install(&self, vm: &Machine) -> Result<()> {
        let fs = vm.fs();
        fs.create_dir_all("/usr/bin")?;
        let path = format!("/usr/bin/{}", self.name);
        if fs.symlink_metadata(&path).is_ok() {
            return Err(Error::Configuration("program already exists"));
        }
        fs.write(
            &path,
            include_bytes!(concat!(env!("OUT_DIR"), "/init-exec")),
        )?;
        fs.set_permissions(path, 0o755)
    }
}

pub(crate) fn validate(programs: &[Program]) -> Result<()> {
    let mut names = BTreeSet::new();
    if programs.iter().any(|p| !names.insert(&p.name)) {
        return Err(Error::Configuration("duplicate program"));
    }
    Ok(())
}

/// The guest process's pipes and files. stdin is read on demand. Guest file
/// operations execute in the invoking process, including for relative paths.
pub struct Process {
    pub id: u32,
    pub args: Vec<String>,
    pub current_dir: String,
    pub env: BTreeMap<String, String>,
    stream: Stream,
}

impl Process {
    fn request(&mut self, op: u8, bytes: &[u8]) -> io::Result<Vec<u8>> {
        wire::send(&mut self.stream, op, bytes)?;
        match wire::recv(&mut self.stream)? {
            (wire::OK, data) => Ok(data),
            (wire::FAILURE, data) => Err(io::Error::other(
                String::from_utf8_lossy(&data).into_owned(),
            )),
            _ => Err(io::ErrorKind::InvalidData.into()),
        }
    }
    pub fn stdin(&mut self) -> impl Read + '_ {
        Input(self)
    }
    pub fn stdout(&mut self) -> impl Write + '_ {
        Output(self, wire::STDOUT)
    }
    pub fn stderr(&mut self) -> impl Write + '_ {
        Output(self, wire::STDERR)
    }
    pub fn read(&mut self, path: &str) -> io::Result<Vec<u8>> {
        self.request(wire::READ, path.as_bytes())
    }
    pub fn write(&mut self, path: &str, data: &[u8]) -> io::Result<()> {
        if path.contains('\0') || path.len() + 1 + data.len() > wire::LIMIT {
            return Err(io::ErrorKind::InvalidInput.into());
        }
        self.request(wire::WRITE, &[path.as_bytes(), &[0], data].concat())?;
        Ok(())
    }
}

struct Input<'a>(&'a mut Process);
impl Read for Input<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let data = self
            .0
            .request(wire::STDIN, &vec![0; buf.len().min(16384)])?;
        let dest = buf
            .get_mut(..data.len())
            .ok_or(io::ErrorKind::InvalidData)?;
        dest.copy_from_slice(&data);
        Ok(data.len())
    }
}

struct Output<'a>(&'a mut Process, u8);
impl Write for Output<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let n = bytes.len().min(16384);
        self.0.request(self.1, &bytes[..n])?;
        Ok(n)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

pub(crate) fn serve(programs: &[Program], mut stream: Stream) -> io::Result<()> {
    let invalid = io::ErrorKind::InvalidData;
    let (op, data) = wire::recv(&mut stream)?;
    if op != wire::HELLO {
        return Err(invalid.into());
    }
    let mut items = std::str::from_utf8(&data).map_err(|_| invalid)?.split('\0');
    let id = items.next().ok_or(invalid)?.parse().map_err(|_| invalid)?;
    let current_dir = items.next().ok_or(invalid)?.to_owned();
    let count = items
        .next()
        .ok_or(invalid)?
        .parse::<usize>()
        .map_err(|_| invalid)?;
    if count == 0 || count > data.len() {
        return Err(invalid.into());
    }
    let name = items
        .next()
        .and_then(|p| p.rsplit('/').next())
        .ok_or(invalid)?;
    let program = programs.iter().find(|p| p.name == name).ok_or(invalid)?;
    let args: Vec<_> = items.by_ref().take(count - 1).map(str::to_owned).collect();
    if args.len() != count - 1 {
        return Err(invalid.into());
    }
    let env = items
        .filter_map(|s| s.split_once('=').map(|(k, v)| (k.into(), v.into())))
        .collect();
    let mut process = Process {
        id,
        args,
        current_dir,
        env,
        stream,
    };
    let status = match (program.handler)(&mut process) {
        Ok(code) => code,
        Err(e) => {
            writeln!(process.stderr(), "{name}: {e}")?;
            1
        }
    };
    process.request(wire::EXIT, &[status])?;
    Ok(())
}
