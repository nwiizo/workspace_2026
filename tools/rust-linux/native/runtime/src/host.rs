//! Imports for the pinned single-CPU kernel. The build maps the preview1
//! namespace to "hasi" to prevent wasm2rs from calling host WASI defaults.
#[macro_use]
mod devices;
mod timer;

use crate::{Error, tasks::Task};
use rust_linux_kernel::Imports;
use std::io::Write;
use std::{fs::File, io::Read, ops::Range};

fn args(randomize: bool) -> [&'static [u8]; 2] {
    [
        b"vmlinux\0",
        if randomize {
            b"console=hvc0 rdinit=/init kw.aslr=1\0"
        } else {
            b"console=hvc0 rdinit=/init\0"
        },
    ]
}
const AGAIN: i32 = 6;
const BADF: i32 = 8;
const FAULT: i32 = 21;
const INVAL: i32 = 28;
const IO: i32 = 29;
const NOENT: i32 = 44;

#[derive(Default)]
pub struct State {
    pub memory: Vec<u8>,
    initrd: Vec<u8>,
    position: Option<usize>,
    verbose: bool,
}

impl State {
    pub fn new(ram: usize, initrd: Vec<u8>, verbose: bool) -> Self {
        Self {
            memory: vec![0; ram],
            initrd,
            position: None,
            verbose,
        }
    }

    fn put(&mut self, address: i32, bytes: &[u8]) -> i32 {
        let Some(dest) = self
            .memory
            .get_mut(address as usize..)
            .and_then(|tail| tail.get_mut(..bytes.len()))
        else {
            return FAULT;
        };
        dest.copy_from_slice(bytes);
        0
    }

    fn vectors(&self, address: i32, count: i32) -> Option<Vec<Range<usize>>> {
        if !(0..=1024).contains(&count) {
            return None;
        }
        let entries = self
            .memory
            .get(address as usize..)?
            .get(..count as usize * 8)?;
        entries
            .as_chunks::<8>()
            .0
            .iter()
            .map(|entry| {
                let start = u32::from_le_bytes(entry[..4].try_into().ok()?) as usize;
                let len = u32::from_le_bytes(entry[4..].try_into().ok()?) as usize;
                let end = start.checked_add(len)?;
                (end <= self.memory.len()).then_some(start..end)
            })
            .collect()
    }
}

impl Imports for Task {
    disabled_devices!();
    fn unkernel_wasm_snapshot_point(&mut self, result: i32, _: i64, free: i64, bits: i64) -> i32 {
        self.bus.checkpoint.capture(self, result, free, bits);
        0
    }

    fn unkernel_wasm_driver_vsock_init(&mut self, cid: i32, max: i32) -> i32 {
        self.bus.init(cid, max)
    }

    fn unkernel_wasm_driver_vsock_rx_len(&mut self) -> i32 {
        self.bus.front_len()
    }

    fn unkernel_wasm_driver_vsock_recv(&mut self, ptr: i64, max: i32) -> i32 {
        let Some(frame) = self.bus.pop() else {
            return 0;
        };
        if ptr != 0 {
            let Some(buf) = self
                .state
                .memory
                .get_mut(ptr as usize..)
                .and_then(|b| b.get_mut(..frame.len().min(max.max(0) as usize)))
            else {
                return -5;
            };
            buf.copy_from_slice(&frame[..buf.len()]);
        }
        frame.len() as i32
    }

    fn unkernel_wasm_driver_vsock_send(&mut self, header: i64, ptr: i64, len: i32) -> i32 {
        let Some(header) = self
            .memory()
            .get(header as usize..)
            .and_then(|b| b.first_chunk::<44>())
        else {
            return -5;
        };
        let Some(data) = self
            .memory()
            .get(ptr as usize..)
            .and_then(|b| b.get(..len as usize))
        else {
            return -5;
        };
        self.bus.receive(header, data)
    }

    fn unkernel_wasm_driver_vsock_keep(&mut self, _: i32, _: i32) -> i32 {
        0
    }

    fn memory(&self) -> &[u8] {
        &self.state.memory
    }
    fn memory_mut(&mut self) -> &mut Vec<u8> {
        &mut self.state.memory
    }

    fn unkernel_wasm_switch_to(&mut self, prev: i64, next: i64, new: i32, dead: i32) -> i64 {
        self.switch(prev, next, new != 0, dead != 0)
    }

    fn unkernel_wasm_driver_console_size(&mut self) -> i32 {
        (120 << 16) | 40
    }

    fn unkernel_wasm_dump_stacktrace(&mut self, ptr: i64, size: i64) {
        if size > 0
            && let Some(first) = self.state.memory.get_mut(ptr as usize)
        {
            *first = 0;
        }
    }

    fn hasi_snapshot_preview1_args_sizes_get(&mut self, argc: i32, size: i32) -> i32 {
        let args = args(self.bus.randomize_addresses);
        let total = args.iter().map(|s| s.len() as u32).sum::<u32>();
        if self.state.put(argc, &(args.len() as u32).to_le_bytes()) != 0 {
            return FAULT;
        }
        self.state.put(size, &total.to_le_bytes())
    }

    fn hasi_snapshot_preview1_args_get(&mut self, argv: i32, mut buf: i32) -> i32 {
        for (index, arg) in args(self.bus.randomize_addresses).iter().enumerate() {
            if self
                .state
                .put(argv.wrapping_add(index as i32 * 4), &buf.to_le_bytes())
                != 0
                || self.state.put(buf, arg) != 0
            {
                return FAULT;
            }
            buf += arg.len() as i32;
        }
        0
    }

    fn hasi_snapshot_preview1_random_get(&mut self, ptr: i32, len: i32) -> i32 {
        let Some(bytes) = self
            .state
            .memory
            .get_mut(ptr as usize..)
            .and_then(|tail| tail.get_mut(..len as usize))
        else {
            return FAULT;
        };
        match File::open("/dev/urandom").and_then(|mut f| f.read_exact(bytes)) {
            Ok(()) => 0,
            Err(_) => IO,
        }
    }

    fn hasi_snapshot_preview1_proc_exit(&mut self, code: i32) {
        self.finish(Err(Error::KernelExit(code)));
    }

    fn hasi_snapshot_preview1_clock_time_get(&mut self, id: i32, _: i64, ptr: i32) -> i32 {
        self.check_deadline();
        let Some(now) = self.clock(id) else {
            return INVAL;
        };
        self.state.put(ptr, &now.to_le_bytes())
    }

    fn hasi_snapshot_preview1_poll_oneoff(
        &mut self,
        input: i32,
        out: i32,
        count: i32,
        ready: i32,
    ) -> i32 {
        self.check_deadline();
        self.poll(input, out, count, ready)
    }

    fn hasi_snapshot_preview1_sched_yield(&mut self) -> i32 {
        self.check_deadline();
        std::thread::yield_now();
        0
    }

    fn hasi_snapshot_preview1_fd_prestat_get(&mut self, fd: i32, buf: i32) -> i32 {
        if fd != 3 {
            return BADF;
        }
        self.state.put(buf, &[0, 0, 0, 0, 1, 0, 0, 0])
    }

    fn hasi_snapshot_preview1_path_open(
        &mut self,
        dir: i32,
        _: i32,
        ptr: i32,
        len: i32,
        flags: i32,
        _: i64,
        _: i64,
        _: i32,
        out: i32,
    ) -> i32 {
        if dir != 3 {
            return BADF;
        }
        let Some(path) = self
            .memory()
            .get(ptr as usize..)
            .and_then(|tail| tail.get(..len as usize))
        else {
            return FAULT;
        };
        if !matches!(path, b"initrd" | b"/initrd" | b"./initrd") {
            return NOENT;
        }
        if flags != 0 || self.state.position.is_some() {
            return INVAL;
        }
        if self.state.put(out, &4u32.to_le_bytes()) != 0 {
            return FAULT;
        }
        self.state.position = Some(0);
        0
    }

    fn hasi_snapshot_preview1_fd_close(&mut self, fd: i32) -> i32 {
        if fd == 4 && self.state.position.take().is_some() {
            0
        } else {
            BADF
        }
    }

    fn hasi_snapshot_preview1_fd_filestat_get(&mut self, fd: i32, buf: i32) -> i32 {
        let mut stat = [0; 64];
        stat[16] = match fd {
            0..=2 => 2,
            3 => 3,
            4 if self.state.position.is_some() => {
                stat[32..40].copy_from_slice(&(self.state.initrd.len() as u64).to_le_bytes());
                4
            }
            _ => return BADF,
        };
        stat[24] = 1;
        self.state.put(buf, &stat)
    }

    fn hasi_snapshot_preview1_fd_read(&mut self, fd: i32, ptr: i32, count: i32, out: i32) -> i32 {
        if fd == 0 {
            return AGAIN;
        }
        let Some(mut pos) = self.state.position.filter(|_| fd == 4) else {
            return BADF;
        };
        let Some(ranges) = self.state.vectors(ptr, count) else {
            return FAULT;
        };
        let start = pos;
        for range in ranges {
            let len = range.len().min(self.state.initrd.len() - pos);
            self.state.memory[range.start..range.start + len]
                .copy_from_slice(&self.state.initrd[pos..pos + len]);
            pos += len;
        }
        self.state.position = Some(pos);
        self.state.put(out, &((pos - start) as u32).to_le_bytes())
    }

    fn hasi_snapshot_preview1_fd_write(&mut self, fd: i32, ptr: i32, count: i32, out: i32) -> i32 {
        if fd != 1 && fd != 2 {
            return BADF;
        }
        let Some(ranges) = self.state.vectors(ptr, count) else {
            return FAULT;
        };
        let mut total = 0u32;
        for range in ranges {
            let Some(next) = total.checked_add(range.len() as u32) else {
                return INVAL;
            };
            total = next;
            if self.state.verbose
                && std::io::stderr()
                    .write_all(&self.state.memory[range])
                    .is_err()
            {
                return IO;
            }
        }
        self.state.put(out, &total.to_le_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_guest_pointers_are_rejected_before_io() {
        let mut state = State::new(32, vec![], false);
        assert_eq!(state.put(31, &[1, 2]), FAULT);
        assert_eq!(state.put(-1, &[1]), FAULT);
        assert!(state.vectors(25, 1).is_none());
        assert!(state.vectors(0, -1).is_none());
        assert_eq!(state.put(0, &28u32.to_le_bytes()), 0);
        assert_eq!(state.put(4, &4u32.to_le_bytes()), 0);
        assert_eq!(state.vectors(0, 1).and_then(|mut v| v.pop()), Some(28..32));
        assert_eq!(state.put(4, &5u32.to_le_bytes()), 0);
        assert!(state.vectors(0, 1).is_none());
    }
}
