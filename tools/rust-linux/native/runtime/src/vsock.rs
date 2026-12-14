//! Bidirectional virtio-vsock streams. One lock protects both credit accounting
//! and enqueueing, so readers and writers never have to lock the guest CPU.
use std::{
    collections::{HashMap, VecDeque},
    io::{self, Read, Write},
    sync::{
        Arc, Condvar, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};

const HEADER: usize = 44;
const WINDOW: usize = 256 * 1024;
const MAX_CONNECTIONS: usize = 128;
const KWTTY: u32 = 1022;
type Ports = (u32, u32); // (host, guest)
const REQUEST: u16 = 1;
const RESPONSE: u16 = 2;
const RESET: u16 = 3;
const SHUTDOWN: u16 = 4;
const DATA: u16 = 5;
const CREDIT: u16 = 6;
const ASK_CREDIT: u16 = 7;

#[derive(Default)]
struct Connection {
    open: bool,
    eof: bool,
    broken: bool,
    received: VecDeque<u8>,
    consumed: u32,
    advertised: u32,
    sent: u32,
    peer_consumed: u32,
    peer_window: u32,
}

#[derive(Default)]
struct Device {
    cid: u64,
    max_chunk: usize,
    next_port: u32,
    clients: HashMap<Ports, Connection>,
    frames: VecDeque<Vec<u8>>,
}

impl Device {
    fn send(&mut self, port: Ports, op: u16, flags: u32, data: &[u8]) {
        let mut packet = Vec::with_capacity(HEADER + data.len());
        let credit = self.clients.get_mut(&port).map_or(0, |c| {
            c.advertised = c.consumed;
            c.consumed
        });
        packet.extend(2u64.to_le_bytes());
        packet.extend(self.cid.to_le_bytes());
        packet.extend(port.0.to_le_bytes());
        packet.extend(port.1.to_le_bytes());
        packet.extend((data.len() as u32).to_le_bytes());
        packet.extend(1u16.to_le_bytes());
        packet.extend(op.to_le_bytes());
        packet.extend(flags.to_le_bytes());
        packet.extend((WINDOW as u32).to_le_bytes());
        packet.extend(credit.to_le_bytes());
        packet.extend_from_slice(data);
        self.frames.push_back(packet);
    }
}

#[derive(Default)]
pub(crate) struct Bus {
    pub randomize_addresses: bool,
    programs: Arc<[crate::Program]>,
    mounts: Arc<[crate::Mount]>,
    max_programs: usize,
    device: Mutex<Device>,
    changed: Condvar,
    pub irq: AtomicUsize,
    pub checkpoint: crate::snapshot::Request,
    pub clock_base: std::sync::atomic::AtomicU64,
    pub closed: AtomicBool,
    pub pending: AtomicBool,
}

impl Bus {
    pub fn new(config: &crate::Config) -> Self {
        Self {
            randomize_addresses: config.randomize_addresses,
            programs: config.programs.clone().into(),
            max_programs: config.max_programs,
            mounts: config.mounts.clone().into(),
            ..Self::default()
        }
    }
    fn lock(&self) -> MutexGuard<'_, Device> {
        self.device.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn wait<'a>(
        &self,
        guard: MutexGuard<'a, Device>,
        deadline: Option<Instant>,
    ) -> io::Result<MutexGuard<'a, Device>> {
        if self.closed.load(Ordering::Acquire) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if let Some(end) = deadline {
            let remaining = end
                .checked_duration_since(Instant::now())
                .ok_or(io::ErrorKind::TimedOut)?;
            let (guard, status) = self
                .changed
                .wait_timeout(guard, remaining)
                .unwrap_or_else(|e| e.into_inner());
            if status.timed_out() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            Ok(guard)
        } else {
            Ok(self.changed.wait(guard).unwrap_or_else(|e| e.into_inner()))
        }
    }

    pub fn close(&self) {
        let _guard = self.lock();
        self.closed.store(true, Ordering::Release);
        self.changed.notify_all();
    }

    pub fn init(&self, cid: i32, max: i32) -> i32 {
        if cid < 3 || max <= HEADER as i32 {
            return -22;
        }
        let mut d = self.lock();
        d.cid = cid as u64;
        d.max_chunk = (max as usize - HEADER).min(65536);
        self.changed.notify_all();
        0
    }

    pub fn params(&self) -> (u32, u32, u32) {
        let d = self.lock();
        (d.cid as u32, (d.max_chunk + HEADER) as u32, d.next_port)
    }
    pub fn restore(&self, cid: u32, max: u32, port: u32, base: u64) {
        self.init(cid as i32, max as i32);
        self.lock().next_port = port;
        self.clock_base.store(base, Ordering::Release);
    }
    pub fn front_len(&self) -> i32 {
        self.lock().frames.front().map_or(0, |f| f.len() as i32)
    }

    pub fn pop(&self) -> Option<Vec<u8>> {
        let mut d = self.lock();
        let next = d.frames.pop_front();
        self.pending.store(!d.frames.is_empty(), Ordering::Release);
        self.changed.notify_all();
        next
    }

    pub fn receive(self: &Arc<Self>, header: &[u8; HEADER], data: &[u8]) -> i32 {
        let word =
            |i: usize| u32::from_le_bytes([header[i], header[i + 1], header[i + 2], header[i + 3]]);
        let mut d = self.lock();
        if header[..8] != d.cid.to_le_bytes()
            || header[8..16] != 2u64.to_le_bytes()
            || word(24) as usize != data.len()
            || word(28) as u16 != 1
        {
            return -22;
        }
        let port = (word(20), word(16));
        let op = (word(28) >> 16) as u16;
        if op == REQUEST {
            let count = d.clients.keys().filter(|(host, _)| *host == port.0).count();
            let accept = match port.0 {
                crate::wire::PORT => !self.programs.is_empty() && count < self.max_programs,
                crate::mount::PORT => !self.mounts.is_empty() && count < self.mounts.len(),
                _ => false,
            };
            if !accept || d.clients.len() >= MAX_CONNECTIONS || d.clients.contains_key(&port) {
                d.send(port, RESET, 0, &[]);
                self.pending.store(true, Ordering::Release);
                return 0;
            }
            d.clients.insert(
                port,
                Connection {
                    open: true,
                    peer_window: word(36).min(WINDOW as u32),
                    ..Default::default()
                },
            );
            d.send(port, RESPONSE, 0, &[]);
            self.pending.store(true, Ordering::Release);
            drop(d);
            let programs = self.programs.clone();
            let mounts = self.mounts.clone();
            let stream = Stream {
                inner: Arc::new(Endpoint {
                    bus: self.clone(),
                    port,
                }),
                deadline: None,
            };
            // Dropping the stream on spawn failure resets the connection. No
            // callback runs under the device lock or on the kernel's CPU.
            let _ = std::thread::Builder::new()
                .name("guest-service".into())
                .spawn(move || {
                    if port.0 == crate::mount::PORT {
                        let _ = crate::mount::serve(&mounts, stream);
                    } else {
                        let _ = crate::program::serve(&programs, stream);
                    }
                });
            return 0;
        }
        let Some(c) = d.clients.get_mut(&port) else {
            return 0;
        };
        c.peer_window = word(36).min(WINDOW as u32);
        c.peer_consumed = word(40);
        let reply = match op {
            RESPONSE => {
                c.open = true;
                None
            }
            RESET => {
                c.eof = true;
                c.broken = true;
                None
            }
            SHUTDOWN => {
                c.eof |= word(32) & 2 != 0;
                c.broken |= word(32) & 1 != 0;
                (c.eof && c.broken).then_some(RESET)
            }
            DATA if c.open && c.received.len() + data.len() <= WINDOW => {
                c.received.extend(data);
                None
            }
            CREDIT => None,
            ASK_CREDIT => Some(CREDIT),
            _ => {
                c.eof = true;
                c.broken = true;
                Some(RESET)
            }
        };
        if let Some(reply) = reply {
            d.send(port, reply, 0, &[]);
            self.pending.store(true, Ordering::Release);
        }
        self.changed.notify_all();
        0
    }

    pub fn connect(self: &Arc<Self>, end: Instant) -> io::Result<Stream> {
        let mut d = self.lock();
        while d.cid == 0 {
            d = self.wait(d, Some(end))?;
        }
        loop {
            if self.closed.load(Ordering::Acquire) {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            if d.clients.len() >= MAX_CONNECTIONS {
                return Err(io::Error::other("guest connection limit reached"));
            }
            d.next_port = d.next_port.wrapping_add(1).max(49152);
            let port = (d.next_port, KWTTY);
            d.clients.insert(port, Connection::default());
            d.send(port, REQUEST, 0, &[]);
            self.pending.store(true, Ordering::Release);
            while !d.clients[&port].open && !d.clients[&port].eof {
                d = match self.wait(d, Some(end)) {
                    Ok(next) => next,
                    Err(e) => {
                        let mut d = self.lock();
                        d.clients.remove(&port);
                        d.send(port, RESET, 0, &[]);
                        self.pending.store(true, Ordering::Release);
                        return Err(e);
                    }
                };
            }
            if d.clients[&port].open {
                return Ok(Stream {
                    inner: Arc::new(Endpoint {
                        bus: self.clone(),
                        port,
                    }),
                    deadline: Some(end),
                });
            }
            // During boot the kernel can accept vsock packets before kwtty listens.
            d.clients.remove(&port);
            drop(d);
            if Instant::now() >= end {
                return Err(io::ErrorKind::TimedOut.into());
            }
            std::thread::sleep(Duration::from_millis(10));
            d = self.lock();
        }
    }
}

struct Endpoint {
    bus: Arc<Bus>,
    port: Ports,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        let mut d = self.bus.lock();
        if let Some(c) = d.clients.remove(&self.port)
            && !(c.eof && c.broken)
        {
            d.send(self.port, RESET, 0, &[]);
            self.bus.pending.store(true, Ordering::Release);
        }
    }
}

#[derive(Clone)]
pub(crate) struct Stream {
    inner: Arc<Endpoint>,
    pub deadline: Option<Instant>,
}

impl Stream {
    pub fn shutdown_write(&self) {
        self.inner
            .bus
            .lock()
            .send(self.inner.port, SHUTDOWN, 2, &[]);
        self.inner.bus.pending.store(true, Ordering::Release);
    }

    pub fn abort(&self) {
        let Endpoint { bus, port } = self.inner.as_ref();
        let mut d = bus.lock();
        if let Some(c) = d.clients.get_mut(port) {
            c.broken = true;
            c.eof = true;
            d.send(*port, RESET, 0, &[]);
            bus.pending.store(true, Ordering::Release);
            bus.changed.notify_all();
        }
    }
}

impl Read for Stream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let Endpoint { bus, port } = self.inner.as_ref();
        let mut d = bus.lock();
        loop {
            let c = d.clients.get_mut(port).ok_or(io::ErrorKind::BrokenPipe)?;
            if !c.received.is_empty() {
                let n = c.received.read(buf)?;
                c.consumed = c.consumed.wrapping_add(n as u32);
                if c.consumed.wrapping_sub(c.advertised) >= WINDOW as u32 / 4 {
                    d.send(*port, CREDIT, 0, &[]);
                    bus.pending.store(true, Ordering::Release);
                }
                return Ok(n);
            }
            if c.eof || buf.is_empty() {
                return Ok(0);
            }
            d = bus.wait(d, self.deadline)?;
        }
    }
}

impl Write for Stream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let Endpoint { bus, port } = self.inner.as_ref();
        let mut d = bus.lock();
        loop {
            let limit = buf.len().min(d.max_chunk);
            let room = d.frames.len() < 512;
            let c = d.clients.get_mut(port).ok_or(io::ErrorKind::BrokenPipe)?;
            if c.broken || bus.closed.load(Ordering::Acquire) {
                return Err(io::ErrorKind::BrokenPipe.into());
            }
            let credit = c
                .peer_window
                .saturating_sub(c.sent.wrapping_sub(c.peer_consumed));
            if room && credit > 0 {
                let n = limit.min(credit as usize);
                c.sent = c.sent.wrapping_add(n as u32);
                d.send(*port, DATA, 0, &buf[..n]);
                bus.pending.store(true, Ordering::Release);
                return Ok(n);
            }
            d = bus.wait(d, self.deadline)?;
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
