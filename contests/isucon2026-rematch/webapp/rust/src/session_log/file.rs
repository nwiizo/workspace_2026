//! Logical EOF for the optional, initialized reservation. The unused tail is
//! zero, so existing newline records need neither a new format nor a sidecar.

use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader};
use std::os::unix::fs::FileExt;
use std::path::Path;

use super::Record;

pub(super) struct LogFile {
    pub file: File,
    pub end: u64,
    dirty_end: u64,
    capacity: u64,
    reserve_bytes: u64,
    failed: bool,
}

impl LogFile {
    pub fn open(path: &Path, reserve_bytes: u64) -> io::Result<(Self, Option<String>)> {
        // O_APPEND would make Linux pwrite ignore its offset.
        let file = match OpenOptions::new()
            .create_new(true)
            .write(true)
            .read(true)
            .open(path)
        {
            Ok(file) => {
                let parent = path
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty())
                    .unwrap_or(Path::new("."));
                File::open(parent)?.sync_all()?;
                file
            }
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                OpenOptions::new().write(true).read(true).open(path)?
            }
            Err(err) => return Err(err),
        };
        let (end, generation) = recover(&file)?;
        let mut log = Self {
            capacity: file.metadata()?.len(),
            file,
            end,
            dirty_end: end,
            reserve_bytes,
            failed: false,
        };
        if reserve_bytes == 0 {
            // Also recognizes a reserved log when disabling this feature.
            if log.capacity != end {
                log.file.set_len(end)?;
                log.file.sync_data()?;
                log.capacity = end;
            }
        } else {
            // Clear partial writes and any tail left by an interrupted reset.
            // Zeroing is done at open/growth, never for every normal append.
            let old_capacity = log.capacity;
            log.grow(end.checked_add(1).ok_or_else(too_large)?)?;
            if old_capacity > end {
                zero_range(&log.file, end, old_capacity)?;
                log.file.sync_data()?;
            }
        }
        Ok((log, generation))
    }

    pub fn append(&mut self, line: &[u8]) -> io::Result<()> {
        if self.failed {
            return Err(io::Error::other(
                "session log write failed; reset or reopen required",
            ));
        }
        let next = self
            .end
            .checked_add(line.len() as u64)
            .ok_or_else(too_large)?;
        if self.reserve_bytes != 0 {
            self.grow(next.checked_add(1).ok_or_else(too_large)?)?;
        }
        // Include even a failed partial write in the range cleared by reset.
        self.dirty_end = next;
        if let Err(err) = self.file.write_all_at(line, self.end) {
            self.failed = true;
            return Err(err);
        }
        self.end = next;
        // The byte after the record was already initialized to zero. No extra
        // sentinel write or file-size update is needed in reserved mode.
        Ok(())
    }

    pub fn reset(&mut self) -> io::Result<()> {
        self.failed = true;
        if self.reserve_bytes == 0 {
            self.file.set_len(0)?;
        } else {
            // The remaining reservation is already zero. Clearing only this
            // prefix bounds initialize by actual usage, not reserved capacity.
            zero_range(&self.file, 0, self.dirty_end)?;
        }
        self.file.sync_data()?;
        self.end = 0;
        self.dirty_end = 0;
        self.failed = false;
        Ok(())
    }

    fn grow(&mut self, required: u64) -> io::Result<()> {
        if required <= self.capacity {
            return Ok(());
        }
        let capacity = required
            .div_ceil(self.reserve_bytes)
            .checked_mul(self.reserve_bytes)
            .ok_or_else(too_large)?;
        #[cfg(target_os = "linux")]
        {
            use std::os::fd::AsRawFd;
            let offset = i64::try_from(self.capacity).map_err(|_| too_large())?;
            let len = i64::try_from(capacity - self.capacity).map_err(|_| too_large())?;
            // SAFETY: a live owned fd and checked positive offset/length; this
            // syscall does not read or write userspace memory.
            if unsafe { libc::fallocate(self.file.as_raw_fd(), 0, offset, len) } != 0 {
                return Err(io::Error::last_os_error());
            }
        }
        // fallocate alone leaves unwritten extents. Initialize them and sync
        // before serving writes, so append only overwrites allocated data.
        zero_range(&self.file, self.capacity, capacity)?;
        self.file.sync_data()?;
        self.capacity = capacity;
        Ok(())
    }
}

fn too_large() -> io::Error {
    io::Error::other("session log exceeds supported file size")
}

fn zero_range(file: &File, mut start: u64, end: u64) -> io::Result<()> {
    static ZERO: [u8; 64 * 1024] = [0; 64 * 1024];
    while start < end {
        let len = (end - start).min(ZERO.len() as u64) as usize;
        file.write_all_at(&ZERO[..len], start)?;
        start += len as u64;
    }
    Ok(())
}

/// Stop at the first NUL without allocating a Vec for the entire reservation.
/// Only a complete line advances EOF; an unacknowledged partial tail is dropped.
fn recover(file: &File) -> io::Result<(u64, Option<String>)> {
    let mut reader = BufReader::new(file.try_clone()?);
    let mut line = Vec::new();
    let mut complete = 0;
    let mut generation = None;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            break;
        }
        let delimiter = buf.iter().position(|b| matches!(b, 0 | b'\n'));
        let count = delimiter.map_or(buf.len(), |i| i + 1);
        if buf[count - 1] == 0 {
            break;
        }
        let newline = buf[count - 1] == b'\n';
        line.extend_from_slice(&buf[..count]);
        reader.consume(count);
        if newline {
            complete += line.len() as u64;
            if let Some(Record::Generation(value)) = Record::decode(&line) {
                generation = Some(value);
            }
            line.clear();
        }
    }
    Ok((complete, generation))
}

#[cfg(test)]
mod tests;
