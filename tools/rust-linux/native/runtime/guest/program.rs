//! This process performs I/O with its guest credentials and working directory.
use crate::wire;
use std::{
    env,
    fs::{self, File},
    io::{self, Read, Write},
    os::fd::FromRawFd,
    process::ExitCode,
};

unsafe extern "C" {
    fn socket(domain: i32, kind: i32, protocol: i32) -> i32;
    fn connect(fd: i32, address: *const u32, len: u32) -> i32;
}

fn dial() -> io::Result<File> {
    // Linux AArch64 sockaddr_vm, family followed by a reserved u16,
    // port, VMADDR_CID_HOST and four zero bytes. The target is little-endian.
    let address = [40, wire::PORT, 2, 0];
    // SAFETY: socket takes only scalars. The checked descriptor is new and
    // is moved into exactly one File. address remains valid throughout connect.
    unsafe {
        let fd = socket(40, 1, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let file = File::from_raw_fd(fd);
        super::check(connect(fd, address.as_ptr(), 16))?;
        Ok(file)
    }
}

fn path(bytes: &[u8]) -> io::Result<&str> {
    std::str::from_utf8(bytes).map_err(|_| io::ErrorKind::InvalidData.into())
}

fn handle(op: u8, data: &[u8]) -> io::Result<Vec<u8>> {
    match op {
        wire::STDIN => {
            let mut bytes = vec![0; data.len().min(16384)];
            let n = io::stdin().read(&mut bytes)?;
            bytes.truncate(n);
            return Ok(bytes);
        }
        wire::STDOUT => {
            let mut out = io::stdout().lock();
            out.write_all(data)?;
            out.flush()?;
        }
        wire::STDERR => io::stderr().write_all(data)?,
        wire::READ => {
            let mut bytes = Vec::new();
            File::open(path(data)?)?
                .take(wire::LIMIT as u64 + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() > wire::LIMIT {
                return Err(io::Error::other("file too large"));
            }
            return Ok(bytes);
        }
        wire::WRITE => {
            let n = data
                .iter()
                .position(|b| *b == 0)
                .ok_or(io::ErrorKind::InvalidInput)?;
            let (name, bytes) = (&data[..n], &data[n + 1..]);
            fs::write(path(name)?, bytes)?;
        }
        _ => return Err(io::ErrorKind::InvalidInput.into()),
    }
    Ok(Vec::new())
}

pub fn run() -> io::Result<ExitCode> {
    let mut socket = dial()?;
    let mut hello = vec![
        std::process::id().to_string(),
        env::current_dir()?.to_string_lossy().into_owned(),
        env::args().len().to_string(),
    ];
    hello.extend(env::args());
    hello.extend(env::vars().map(|(key, val)| format!("{key}={val}")));
    wire::send(&mut socket, wire::HELLO, hello.join("\0").as_bytes())?;
    loop {
        let (op, data) = wire::recv(&mut socket)?;
        if let (wire::EXIT, [code]) = (op, data.as_slice()) {
            wire::send(&mut socket, wire::OK, &[])?;
            return Ok(ExitCode::from(*code));
        }
        match handle(op, &data) {
            Ok(bytes) => wire::send(&mut socket, wire::OK, &bytes)?,
            Err(e) => wire::send(&mut socket, wire::FAILURE, e.to_string().as_bytes())?,
        }
    }
}
