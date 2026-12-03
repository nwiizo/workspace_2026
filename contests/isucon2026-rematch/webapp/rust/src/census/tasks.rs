//! 受信接続とアプリが生成したタスクの生存数。census の tasks は主の実行系だけ、
//! こちらはプロセス全体。接続は axum の接続タスクに対応し、keep-alive 中も含む。
//! 外部ライブラリが作るタスクは含めないため、合計を tasks から引いて漏れと判定しない。

#[cfg(test)]
#[path = "http_buffer_probe.rs"]
mod http_buffer_probe;

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};

use axum::serve::Listener;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

pub(crate) struct Counter {
    live: AtomicUsize,
    started: AtomicUsize,
    last_read_windows: AtomicUsize,
    read_windows_gt64k: AtomicUsize,
}

impl Counter {
    const fn new() -> Self {
        Self {
            live: AtomicUsize::new(0),
            started: AtomicUsize::new(0),
            last_read_windows: AtomicUsize::new(0),
            read_windows_gt64k: AtomicUsize::new(0),
        }
    }

    fn enter(&'static self) -> Guard {
        self.started.fetch_add(1, Ordering::Relaxed);
        self.live.fetch_add(1, Ordering::Relaxed);
        Guard {
            counter: self,
            last_read_window: 0,
        }
    }
}

struct Guard {
    counter: &'static Counter,
    last_read_window: usize,
}

impl Guard {
    /// Hyper's offered read window before the optional read chunk limit. This is
    /// a per-live-connection observation, not an allocation or RSS measurement.
    fn observe_read_window(&mut self, size: usize) {
        let previous = self.last_read_window;
        if size == previous {
            return;
        }
        if size > previous {
            self.counter
                .last_read_windows
                .fetch_add(size - previous, Ordering::Relaxed);
        } else {
            self.counter
                .last_read_windows
                .fetch_sub(previous - size, Ordering::Relaxed);
        }
        match (previous > 64 * 1024, size > 64 * 1024) {
            (false, true) => {
                self.counter
                    .read_windows_gt64k
                    .fetch_add(1, Ordering::Relaxed);
            }
            (true, false) => {
                self.counter
                    .read_windows_gt64k
                    .fetch_sub(1, Ordering::Relaxed);
            }
            _ => {}
        }
        self.last_read_window = size;
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.observe_read_window(0);
        self.counter.live.fetch_sub(1, Ordering::Relaxed);
    }
}

pub(crate) static HTTP_80: Counter = Counter::new();
pub(crate) static HTTP_8080: Counter = Counter::new();
pub(crate) static HTTP_8081: Counter = Counter::new();
pub(crate) static HTTP_8082: Counter = Counter::new();
pub(crate) static HTTP_OTHER: Counter = Counter::new();
pub(crate) static REQUEST_MAIN: Counter = Counter::new();
pub(crate) static REQUEST_PRIORITY: Counter = Counter::new();
pub(crate) static BULK: Counter = Counter::new();
pub(crate) static DRAIN: Counter = Counter::new();
pub(crate) static SIGN: Counter = Counter::new();

fn enabled() -> bool {
    if !cfg!(feature = "measure") {
        return false;
    }
    static ENABLED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var("ISUREAL_MEMORY_CENSUS_SECS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .is_some_and(|secs| secs > 0)
    });
    *ENABLED
}

/// spawn 前に数え始め、未 poll のキャンセル・panic・正常終了でも減らす。
pub(crate) fn track<F: Future>(
    counter: &'static Counter,
    future: F,
) -> impl Future<Output = F::Output> {
    tracked(future, enabled().then(|| counter.enter()))
}

async fn tracked<F: Future>(future: F, guard: Option<Guard>) -> F::Output {
    let _guard = guard;
    future.await
}

pub(super) fn snapshot() -> String {
    use std::fmt::Write;
    let mut out = String::from("task_sources_live_started=");
    for (index, (name, counter)) in [
        ("http80", &HTTP_80),
        ("http8080", &HTTP_8080),
        ("http8081", &HTTP_8081),
        ("http8082", &HTTP_8082),
        ("http_other", &HTTP_OTHER),
        ("request_main", &REQUEST_MAIN),
        ("request_priority", &REQUEST_PRIORITY),
        ("bulk", &BULK),
        ("drain", &DRAIN),
        ("sign", &SIGN),
    ]
    .into_iter()
    .enumerate()
    {
        if index > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{name}:{}/{}",
            counter.live.load(Ordering::Relaxed),
            counter.started.load(Ordering::Relaxed)
        );
    }
    // Gauges over live connections, with independent atomic samples. A partially
    // filled buffer can offer less than its allocation; idle status is unknown.
    out.push_str(" http_last_read_window_bytes_gt64k=");
    for (index, (name, counter)) in [
        ("http80", &HTTP_80),
        ("http8080", &HTTP_8080),
        ("http8081", &HTTP_8081),
        ("http8082", &HTTP_8082),
        ("http_other", &HTTP_OTHER),
    ]
    .into_iter()
    .enumerate()
    {
        if index > 0 {
            out.push(',');
        }
        let _ = write!(
            out,
            "{name}:{}/{}",
            counter.last_read_windows.load(Ordering::Relaxed),
            counter.read_windows_gt64k.load(Ordering::Relaxed)
        );
    }
    out
}

/// accept のエラー処理・待機は axum の既存 Listener に任せ、IO の所有期間だけ数える。
pub(crate) struct TrackedListener<L> {
    inner: L,
    counter: &'static Counter,
    read_chunk: Option<u64>,
}

impl<L> TrackedListener<L> {
    pub(crate) fn new(inner: L, port: u16) -> Self {
        let counter = match port {
            80 => &HTTP_80,
            8080 => &HTTP_8080,
            8081 => &HTTP_8081,
            8082 => &HTTP_8082,
            _ => &HTTP_OTHER,
        };
        static READ_CHUNK: std::sync::LazyLock<Option<u64>> = std::sync::LazyLock::new(|| {
            std::env::var("ISUREAL_HTTP_READ_CHUNK_BYTES")
                .ok()
                .and_then(|value| value.parse().ok())
                .filter(|bytes| *bytes > 0)
        });
        Self {
            inner,
            counter,
            read_chunk: *READ_CHUNK,
        }
    }
}

impl<L: Listener> Listener for TrackedListener<L> {
    type Io = TrackedIo<L::Io>;
    type Addr = L::Addr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (inner, addr) = self.inner.accept().await;
        let guard = enabled().then(|| self.counter.enter());
        (
            TrackedIo {
                inner,
                _guard: guard,
                read_chunk: self.read_chunk,
            },
            addr,
        )
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

pub(crate) struct TrackedIo<I> {
    pub(crate) inner: I,
    _guard: Option<Guard>,
    read_chunk: Option<u64>,
}

impl<I: AsyncRead + Unpin> AsyncRead for TrackedIo<I> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        use tokio::io::AsyncReadExt;
        let this = self.get_mut();
        if let Some(guard) = &mut this._guard {
            guard.observe_read_window(buf.remaining());
        }
        match this.read_chunk {
            // 1回ごとにTakeを作り直す。総受信量やヘッダの上限は変えず、hyperの適応read bufferが
            // 大きなuploadで拡大しkeep-alive中も保持する量を抑える。未設定/0は従来の読み取り。
            Some(limit) => Pin::new(&mut (&mut this.inner).take(limit)).poll_read(cx, buf),
            None => Pin::new(&mut this.inner).poll_read(cx, buf),
        }
    }
}

impl<I: AsyncWrite + Unpin> AsyncWrite for TrackedIo<I> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, bufs)
    }
}

#[cfg(test)]
mod tests;
