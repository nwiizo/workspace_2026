//! Shared with the guest executable. One synchronous request at a time.
use std::io::{self, Read, Write};

pub const PORT: u32 = 23000;
pub const HELLO: u8 = 0;
pub const STDIN: u8 = 1;
pub const STDOUT: u8 = 2;
pub const STDERR: u8 = 3;
pub const EXIT: u8 = 4;
pub const READ: u8 = 5;
pub const WRITE: u8 = 6;
pub const OK: u8 = 7;
pub const FAILURE: u8 = 8;
pub const LIMIT: usize = 1 << 20;

pub fn send(stream: &mut impl Write, op: u8, data: &[u8]) -> io::Result<()> {
    if data.len() > LIMIT {
        return Err(io::ErrorKind::InvalidInput.into());
    }
    let mut header = [op; 5];
    header[1..].copy_from_slice(&(data.len() as u32).to_le_bytes());
    stream.write_all(&header)?;
    stream.write_all(data)
}

pub fn recv(stream: &mut impl Read) -> io::Result<(u8, Vec<u8>)> {
    let mut op = [0];
    let mut size = [0; 4];
    stream.read_exact(&mut op)?;
    stream.read_exact(&mut size)?;
    let len = u32::from_le_bytes(size) as usize;
    if len > LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut data = vec![0; len];
    stream.read_exact(&mut data)?;
    Ok((op[0], data))
}
