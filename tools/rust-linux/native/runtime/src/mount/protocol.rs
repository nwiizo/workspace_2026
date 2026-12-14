//! 9P2000.L. Each fid holds a path relative to the already opened export.
//! All host filesystem operations are performed through that handle.
use super::Mount;
use cap_std::fs::{File, Metadata, MetadataExt, OpenOptions, OpenOptionsExt};
use std::{
    collections::HashMap,
    io::{self, ErrorKind, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

const MAX: usize = 128 << 10;
const MAX_FIDS: usize = 4096;
const MAX_OPEN: usize = 128;
const INVALID: ErrorKind = ErrorKind::InvalidData;
const VERSION: u8 = 100;
const ATTACH: u8 = 104;
const FLUSH: u8 = 108;
const WALK: u8 = 110;
const READ: u8 = 116;
const WRITE: u8 = 118;
const CLUNK: u8 = 120;
const REMOVE: u8 = 122;
const STATFS: u8 = 8;
const OPEN: u8 = 12;
const CREATE: u8 = 14;
const READLINK: u8 = 22;
const GETATTR: u8 = 24;
const SETATTR: u8 = 26;
const READDIR: u8 = 40;
const FSYNC: u8 = 50;
const MKDIR: u8 = 72;
const RENAMEAT: u8 = 74;
const UNLINKAT: u8 = 76;

struct Request<'a>(&'a [u8]);

impl<'a> Request<'a> {
    fn bytes(&mut self, n: usize) -> io::Result<&'a [u8]> {
        let (first, tail) = self.0.split_at_checked(n).ok_or(INVALID)?;
        self.0 = tail;
        Ok(first)
    }
    fn word<const N: usize>(&mut self) -> io::Result<[u8; N]> {
        self.bytes(N)?.try_into().map_err(|_| INVALID.into())
    }
    fn short(&mut self) -> io::Result<u16> {
        Ok(u16::from_le_bytes(self.word()?))
    }
    fn int(&mut self) -> io::Result<u32> {
        Ok(u32::from_le_bytes(self.word()?))
    }
    fn long(&mut self) -> io::Result<u64> {
        Ok(u64::from_le_bytes(self.word()?))
    }
    fn text(&mut self) -> io::Result<&'a str> {
        let len = self.short()?;
        std::str::from_utf8(self.bytes(len.into())?).map_err(|_| INVALID.into())
    }
    fn name(&mut self) -> io::Result<&'a str> {
        let s = self.text()?;
        if matches!(s, "" | "." | "..") || s.contains(['/', '\\', '\0']) || s.len() > 255 {
            return Err(INVALID.into());
        }
        Ok(s)
    }
}

fn text(out: &mut Vec<u8>, s: &str) -> io::Result<()> {
    out.extend(u16::try_from(s.len()).map_err(|_| INVALID)?.to_le_bytes());
    out.extend(s.as_bytes());
    Ok(())
}

fn qid(out: &mut Vec<u8>, meta: &Metadata) {
    out.push(if meta.is_dir() {
        128
    } else if meta.is_symlink() {
        2
    } else {
        0
    });
    out.extend((meta.mtime_nsec() as u32 ^ meta.mtime() as u32).to_le_bytes());
    out.extend(meta.ino().to_le_bytes());
}

fn attributes(out: &mut Vec<u8>, meta: &Metadata) {
    out.extend(0x7ffu64.to_le_bytes());
    qid(out, meta);
    for n in [meta.mode(), 1000, 1000] {
        out.extend(n.to_le_bytes());
    }
    for n in [
        meta.nlink(),
        0,
        meta.len(),
        4096,
        meta.blocks(),
        meta.atime() as u64,
        meta.atime_nsec() as u64,
        meta.mtime() as u64,
        meta.mtime_nsec() as u64,
        meta.ctime() as u64,
        meta.ctime_nsec() as u64,
        0,
        0,
        0,
        0,
    ] {
        out.extend(n.to_le_bytes());
    }
}

fn errno(error: io::Error) -> u32 {
    match error.kind() {
        ErrorKind::NotFound => 2,
        ErrorKind::PermissionDenied => 13,
        ErrorKind::AlreadyExists => 17,
        ErrorKind::NotADirectory => 20,
        ErrorKind::IsADirectory => 21,
        ErrorKind::ReadOnlyFilesystem => 30,
        ErrorKind::DirectoryNotEmpty => 39,
        ErrorKind::Unsupported => 95,
        ErrorKind::InvalidData | ErrorKind::InvalidInput => 22,
        _ => 5,
    }
}

#[derive(Default)]
pub(super) struct Session {
    mount: Option<usize>,
    fids: HashMap<u32, Fid>,
    size: usize,
}

struct Fid {
    path: PathBuf,
    file: Option<File>,
}

impl Session {
    pub(super) fn run(
        &mut self,
        mounts: &[Mount],
        stream: &mut (impl Read + Write),
    ) -> io::Result<()> {
        self.size = MAX;
        loop {
            let mut header = [0; 7];
            stream.read_exact(&mut header)?;
            let size = u32::from_le_bytes(header[..4].try_into().map_err(|_| INVALID)?) as usize;
            if !(7..=self.size).contains(&size) {
                return Err(INVALID.into());
            }
            let mut data = vec![0; size - 7];
            stream.read_exact(&mut data)?;
            let op = header[4];
            let mut reply = header.to_vec();
            if let Err(err) = self.reply(mounts, op, &mut Request(&data), &mut reply) {
                reply.truncate(7);
                reply[4] = 7;
                reply.extend(errno(err).to_le_bytes());
            } else {
                reply[4] = op + 1;
            }
            let len = reply.len();
            if len > self.size {
                return Err(INVALID.into());
            }
            reply[..4].copy_from_slice(&(len as u32).to_le_bytes());
            stream.write_all(&reply)?;
        }
    }
    fn set(&mut self, id: u32, path: PathBuf, file: Option<File>) -> io::Result<()> {
        if self.fids.len() >= MAX_FIDS && !self.fids.contains_key(&id) {
            return Err(io::Error::other("too many fids"));
        }
        self.fids.insert(id, Fid { path, file });
        Ok(())
    }
    fn path(&self, id: u32) -> io::Result<PathBuf> {
        self.fids
            .get(&id)
            .map(|f| f.path.clone())
            .ok_or(INVALID.into())
    }
    fn file(&mut self, id: u32) -> io::Result<&mut File> {
        self.fids
            .get_mut(&id)
            .and_then(|f| f.file.as_mut())
            .ok_or(INVALID.into())
    }
    fn reply(
        &mut self,
        mounts: &[Mount],
        op: u8,
        r: &mut Request<'_>,
        out: &mut Vec<u8>,
    ) -> io::Result<()> {
        match op {
            VERSION => {
                let size = r.int()? as usize;
                if size < 4096 || r.text()? != "9P2000.L" {
                    return Err(INVALID.into());
                }
                self.size = size.min(MAX);
                self.fids.clear();
                out.extend((self.size as u32).to_le_bytes());
                return text(out, "9P2000.L");
            }
            ATTACH => {
                let id = r.int()?;
                r.int()?;
                r.text()?;
                let export = r.text()?.parse::<usize>().map_err(|_| INVALID)?;
                if self.mount.is_some_and(|i| i != export) {
                    return Err(ErrorKind::PermissionDenied.into());
                }
                let mount = mounts.get(export).ok_or(ErrorKind::NotFound)?;
                self.mount = Some(export);
                qid(out, &mount.dir.metadata(".")?);
                return self.set(id, PathBuf::from("."), None);
            }
            FLUSH => return Ok(()),
            _ => (),
        }
        let mount = mounts.get(self.mount.ok_or(INVALID)?).ok_or(INVALID)?;
        let dir = &mount.dir;
        let id = r.int()?;
        let mut path = self.path(id)?;
        if !mount.writable
            && matches!(
                op,
                WRITE | CREATE | SETATTR | MKDIR | REMOVE | RENAMEAT | UNLINKAT
            )
        {
            return Err(ErrorKind::ReadOnlyFilesystem.into());
        }
        match op {
            WALK => {
                let new = r.int()?;
                let n = r.short()?;
                if n > 16 {
                    return Err(INVALID.into());
                }
                out.extend(n.to_le_bytes());
                for _ in 0..n {
                    path.push(r.name()?);
                    if path.as_os_str().len() > 4096 {
                        return Err(INVALID.into());
                    }
                    qid(out, &dir.symlink_metadata(&path)?);
                }
                self.set(new, path, None)?;
            }
            GETATTR => attributes(out, &dir.symlink_metadata(path)?),
            READLINK => text(out, dir.read_link_contents(path)?.to_str().ok_or(INVALID)?)?,
            OPEN | CREATE => self.open(mount, id, op == CREATE, r, out)?,
            READ => {
                let offset = r.long()?;
                let count = (r.int()? as usize).min(self.size - 11);
                let file = self.file(id)?;
                file.seek(SeekFrom::Start(offset))?;
                out.resize(11 + count, 0);
                let n = file.read(&mut out[11..])?;
                out.truncate(11 + n);
                out[7..11].copy_from_slice(&(n as u32).to_le_bytes());
            }
            WRITE => {
                let offset = r.long()?;
                let count = r.int()?;
                let data = r.bytes(count as usize)?;
                let file = self.file(id)?;
                file.seek(SeekFrom::Start(offset))?;
                file.write_all(data)?;
                out.extend(count.to_le_bytes());
            }
            FSYNC => self.file(id)?.sync_all()?,
            READDIR => self.readdir(mount, &path, r, out)?,
            CLUNK | REMOVE => {
                self.fids.remove(&id);
                if op == REMOVE {
                    if dir.symlink_metadata(&path)?.is_dir() {
                        dir.remove_dir(path)?;
                    } else {
                        dir.remove_file(path)?;
                    }
                }
            }
            MKDIR => {
                path.push(r.name()?);
                dir.create_dir(&path)?;
                qid(out, &dir.metadata(path)?);
            }
            UNLINKAT => {
                path.push(r.name()?);
                if r.int()? & 0x200 != 0 {
                    dir.remove_dir(path)?;
                } else {
                    dir.remove_file(path)?;
                }
            }
            RENAMEAT => {
                path.push(r.name()?);
                let target = self.path(r.int()?)?.join(r.name()?);
                dir.rename(&path, dir, &target)?;
                for fid in self.fids.values_mut() {
                    if let Ok(tail) = fid.path.strip_prefix(&path) {
                        fid.path = target.join(tail);
                    }
                }
            }
            SETATTR => {
                let mask = r.int()?;
                r.bytes(12)?;
                let len = r.long()?;
                if mask & !0x68 != 0 || mask & 8 == 0 {
                    return Err(ErrorKind::Unsupported.into());
                }
                {
                    // Truncation also updates mtime and ctime on the host.
                    if !dir.symlink_metadata(&path)?.is_file() {
                        return Err(INVALID.into());
                    }
                    dir.open_with(path, OpenOptions::new().write(true))?
                        .set_len(len)?;
                }
            }
            STATFS => {
                out.extend(0x01021997u32.to_le_bytes());
                out.extend(4096u32.to_le_bytes());
                out.extend([0; 48]);
                out.extend(255u32.to_le_bytes());
            }
            _ => return Err(ErrorKind::Unsupported.into()),
        }
        Ok(())
    }
    fn open(
        &mut self,
        mount: &Mount,
        id: u32,
        create: bool,
        r: &mut Request<'_>,
        out: &mut Vec<u8>,
    ) -> io::Result<()> {
        let mut path = self.path(id)?;
        if create {
            path.push(r.name()?);
        }
        let flags = r.int()?;
        let write = flags & 3 != 0 || flags & 0x200 != 0 || create;
        if write && !mount.writable {
            return Err(ErrorKind::ReadOnlyFilesystem.into());
        }
        let dir = &mount.dir;
        if !create {
            let meta = dir.symlink_metadata(&path)?;
            if meta.is_dir() && !write {
                qid(out, &meta);
                out.extend(0u32.to_le_bytes());
                return Ok(());
            }
            if !meta.is_file() {
                return Err(ErrorKind::PermissionDenied.into());
            }
        }
        if self.fids.values().filter(|f| f.file.is_some()).count() >= MAX_OPEN {
            return Err(io::Error::other("too many open files"));
        }
        let mut opts = OpenOptions::new();
        opts.read(flags & 3 != 1)
            .write(write)
            .truncate(flags & 0x200 != 0);
        if create {
            opts.create_new(true).mode(r.int()? & 0o777);
        }
        let file = dir.open_with(&path, &opts)?;
        qid(out, &file.metadata()?);
        out.extend(0u32.to_le_bytes());
        self.set(id, path, Some(file))
    }
    fn readdir(
        &self,
        mount: &Mount,
        path: &Path,
        r: &mut Request<'_>,
        out: &mut Vec<u8>,
    ) -> io::Result<()> {
        let offset = r.long()? as usize;
        let max = (r.int()? as usize).min(self.size - 11);
        out.extend(0u32.to_le_bytes());
        for (index, entry) in mount.dir.read_dir(path)?.enumerate().skip(offset) {
            let name = entry?.file_name();
            let name = name.to_str().ok_or(INVALID)?;
            if out.len() + 24 + name.len() > 11 + max {
                break;
            }
            let meta = mount.dir.symlink_metadata(path.join(name))?;
            qid(out, &meta);
            out.extend((index as u64 + 1).to_le_bytes());
            out.push(if meta.is_dir() {
                4
            } else if meta.is_symlink() {
                10
            } else {
                8
            });
            text(out, name)?;
        }
        let used = out.len() - 11;
        out[7..11].copy_from_slice(&(used as u32).to_le_bytes());
        Ok(())
    }
}
