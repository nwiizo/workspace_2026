//! Guest loopback TCP via kwtty. Publishing is an explicit host capability.
use crate::{Error, Machine, Result, process, vsock::Stream};
use std::{
    io::{self, Read, Write},
    net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

#[derive(Clone)]
pub struct GuestTcpStream {
    stream: Stream,
    timeout: Option<Duration>,
    _vm: Machine,
}

impl GuestTcpStream {
    pub fn shutdown_write(&self) {
        self.stream.shutdown_write();
    }
    pub fn set_timeout(&mut self, timeout: Option<Duration>) {
        self.timeout = timeout;
    }
    fn set_deadline(&mut self) -> io::Result<()> {
        self.stream.deadline = self
            .timeout
            .map(|delay| {
                Instant::now()
                    .checked_add(delay)
                    .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))
            })
            .transpose()?;
        Ok(())
    }
}
impl Read for GuestTcpStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.set_deadline()?;
        self.stream.read(buf)
    }
}
impl Write for GuestTcpStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.set_deadline()?;
        self.stream.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

impl Machine {
    /// Connect to 127.0.0.1 in the guest. No host listener is opened.
    pub fn dial_tcp(&self, port: u16, timeout: Duration) -> Result<GuestTcpStream> {
        if port == 0 {
            return Err(Error::InvalidArgument);
        }
        let deadline = Instant::now()
            .checked_add(timeout)
            .ok_or(Error::InvalidArgument)?;
        Ok(GuestTcpStream {
            stream: process::tcp(self, port, deadline)?,
            timeout: None,
            _vm: self.clone(),
        })
    }

    /// Wait for a guest service instead of guessing its startup time.
    pub fn wait_for_tcp(&self, port: u16, timeout: Duration) -> Result<()> {
        let start = Instant::now();
        while let Some(left) = timeout.checked_sub(start.elapsed()) {
            match self.dial_tcp(port, left) {
                Ok(_) => return Ok(()),
                Err(Error::Guest(_)) => thread::sleep(Duration::from_millis(10).min(left)),
                Err(e) => return Err(e),
            }
        }
        Err(Error::Timeout)
    }

    /// Bind an explicit address. Use 127.0.0.1:0 for an ephemeral local port.
    pub fn publish_tcp(&self, addr: impl ToSocketAddrs, port: u16) -> Result<PublishedPort> {
        if port == 0 {
            return Err(Error::InvalidArgument);
        }
        if self.bus().closed.load(Ordering::Acquire) {
            return Err(Error::Stopped);
        }
        let listener = TcpListener::bind(addr)?;
        listener.set_nonblocking(true)?;
        let addr = listener.local_addr()?;
        let vm = self.clone();
        let stopping = Arc::new(AtomicBool::new(false));
        let signal = stopping.clone();
        let worker = thread::Builder::new()
            .name("guest-publish".into())
            .spawn(move || {
                let mut clients = Vec::<Relay>::new();
                while !signal.load(Ordering::Acquire) && !vm.bus().closed.load(Ordering::Acquire) {
                    clients.retain(|r| !r.worker.is_finished());
                    match listener.accept() {
                        Ok((socket, _)) if clients.len() < 64 => {
                            if let Ok(guest) = vm.dial_tcp(port, Duration::from_secs(2))
                                && let Ok(relay) = Relay::start(socket, guest)
                            {
                                clients.push(relay);
                            }
                        }
                        Ok(_) => (),
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                            thread::park_timeout(Duration::from_millis(10))
                        }
                        Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                        Err(_) => break,
                    }
                }
                for client in clients {
                    client.close();
                }
            })?;
        Ok(PublishedPort {
            addr,
            stopping,
            worker: Some(worker),
        })
    }
}

struct Relay {
    host: TcpStream,
    guest: Stream,
    worker: JoinHandle<()>,
}
impl Relay {
    fn start(host: TcpStream, guest: GuestTcpStream) -> io::Result<Self> {
        let mut incoming = host.try_clone()?;
        let mut outgoing = host.try_clone()?;
        let mut input = guest.stream.clone();
        let mut output = input.clone();
        let worker = thread::Builder::new()
            .name("guest-forward".into())
            .spawn(move || {
                thread::scope(|scope| {
                    scope.spawn(move || {
                        let _ = io::copy(&mut incoming, &mut input);
                        input.shutdown_write();
                    });
                    let _ = io::copy(&mut output, &mut outgoing);
                    let _ = outgoing.shutdown(Shutdown::Both);
                });
            })?;
        Ok(Self {
            host,
            guest: guest.stream,
            worker,
        })
    }
    fn close(self) {
        let _ = self.host.shutdown(Shutdown::Both);
        self.guest.abort();
        let _ = self.worker.join();
    }
}

/// Dropping this guard releases the port and closes active relays.
pub struct PublishedPort {
    addr: SocketAddr,
    stopping: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}
impl PublishedPort {
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }
}
impl Drop for PublishedPort {
    fn drop(&mut self) {
        self.stopping.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            worker.thread().unpark();
            let _ = worker.join();
        }
    }
}
