//! Repeatable loopback experiment for the optional read chunk limit. This observes
//! the read window hyper offers to the IO, not allocator retention or process RSS.
use super::*;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

#[derive(Default)]
struct Reads {
    last_window: AtomicUsize,
    peak_window: AtomicUsize,
    peak_read: AtomicUsize,
    completed: AtomicUsize,
    bytes: AtomicUsize,
}

struct ObservedIo<I> {
    inner: I,
    reads: Arc<Reads>,
}

impl<I: AsyncRead + Unpin> AsyncRead for ObservedIo<I> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        // Observe outside TrackedIo, before its Take reduces this window.
        let window = buf.remaining();
        this.reads.last_window.store(window, Ordering::Relaxed);
        this.reads.peak_window.fetch_max(window, Ordering::Relaxed);
        let before = buf.filled().len();
        let result = Pin::new(&mut this.inner).poll_read(cx, buf);
        if let Poll::Ready(Ok(())) = &result {
            let read = buf.filled().len() - before;
            if read > 0 {
                this.reads.peak_read.fetch_max(read, Ordering::Relaxed);
                this.reads.completed.fetch_add(1, Ordering::Relaxed);
                this.reads.bytes.fetch_add(read, Ordering::Relaxed);
            }
        }
        result
    }
}

impl<I: AsyncWrite + Unpin> AsyncWrite for ObservedIo<I> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        data: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, data)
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
        data: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write_vectored(cx, data)
    }
}

struct ObservedListener {
    inner: TrackedListener<TcpListener>,
    connections: Arc<Mutex<Vec<Arc<Reads>>>>,
}

impl Listener for ObservedListener {
    type Io = ObservedIo<TrackedIo<TcpStream>>;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (inner, address) = self.inner.accept().await;
        inner.inner.set_nodelay(true).unwrap();
        let reads = Arc::new(Reads::default());
        self.connections.lock().unwrap().push(reads.clone());
        (ObservedIo { inner, reads }, address)
    }

    fn local_addr(&self) -> io::Result<Self::Addr> {
        self.inner.local_addr()
    }
}

async fn upload(address: SocketAddr, data: Arc<Vec<u8>>) -> BufReader<TcpStream> {
    let mut client = TcpStream::connect(address).await.unwrap();
    client.set_nodelay(true).unwrap();
    let header = format!(
        "POST / HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n",
        data.len()
    );
    client.write_all(header.as_bytes()).await.unwrap();
    client.write_all(&data).await.unwrap();
    let mut client = BufReader::new(client);
    let mut line = String::new();
    client.read_line(&mut line).await.unwrap();
    assert_eq!(line, "HTTP/1.1 200 OK\r\n");
    let mut content_length = None;
    loop {
        line.clear();
        client.read_line(&mut line).await.unwrap();
        assert!(!line.is_empty(), "response ended before headers");
        if line == "\r\n" {
            break;
        }
        if let Some((name, value)) = line.split_once(':')
            && name.eq_ignore_ascii_case("content-length")
        {
            content_length = Some(value.trim().parse::<usize>().unwrap());
        }
    }
    let length = content_length.unwrap();
    assert!(length < 32);
    let mut response = vec![0; length];
    client.read_exact(&mut response).await.unwrap();
    assert_eq!(response, data.len().to_string().as_bytes());
    client
}

async fn sample(read_chunk: Option<u64>, count: usize, data: Arc<Vec<u8>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let mut tracked = TrackedListener::new(listener, address.port());
    tracked.read_chunk = read_chunk;
    let connections = Arc::new(Mutex::new(Vec::new()));
    let listener = ObservedListener {
        inner: tracked,
        connections: connections.clone(),
    };
    let app = axum::Router::new().route(
        "/",
        axum::routing::post(|body: axum::body::Body| async move {
            let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            assert!(body.iter().all(|byte| *byte == 0x55));
            body.len().to_string()
        }),
    );
    let server = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    let started = Instant::now();
    // Keep all sockets alive after their full response has arrived.
    let clients = tokio::time::timeout(
        Duration::from_secs(30),
        futures_util::future::join_all((0..count).map(|_| upload(address, data.clone()))),
    )
    .await
    .unwrap();
    let elapsed = started.elapsed();
    for _ in 0..4 {
        tokio::task::yield_now().await;
    }
    {
        let connections = connections.lock().unwrap();
        assert_eq!(connections.len(), count);
        let sum = |field: fn(&Reads) -> &AtomicUsize| {
            connections
                .iter()
                .map(|reads| field(reads).load(Ordering::Relaxed))
                .sum::<usize>()
        };
        let max = |field: fn(&Reads) -> &AtomicUsize| {
            connections
                .iter()
                .map(|reads| field(reads).load(Ordering::Relaxed))
                .max()
                .unwrap()
        };
        let peak_read = max(|reads| &reads.peak_read);
        if let Some(limit) = read_chunk {
            assert!(peak_read as u64 <= limit);
        }
        assert!(sum(|reads| &reads.bytes) >= count * data.len());
        if enabled() {
            assert_eq!(HTTP_OTHER.live.load(Ordering::Relaxed), count);
            assert_eq!(
                HTTP_OTHER.last_read_windows.load(Ordering::Relaxed),
                sum(|reads| &reads.last_window)
            );
            assert_eq!(
                HTTP_OTHER.read_windows_gt64k.load(Ordering::Relaxed),
                connections
                    .iter()
                    .filter(|reads| reads.last_window.load(Ordering::Relaxed) > 64 * 1024)
                    .count()
            );
            println!("{}", snapshot());
        }
        println!(
            "read_chunk={read_chunk:?} connections={count} body_bytes={} elapsed_us={} peak_offered_window={} sum_last_offered_window={} successful_reads={} peak_actual_read={peak_read}",
            data.len(),
            elapsed.as_micros(),
            max(|reads| &reads.peak_window),
            sum(|reads| &reads.last_window),
            sum(|reads| &reads.completed)
        );
    }
    drop(clients);
    server.abort();
    let _ = server.await;
    if enabled() {
        tokio::time::timeout(Duration::from_secs(2), async {
            while HTTP_OTHER.live.load(Ordering::Relaxed) != 0 {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(HTTP_OTHER.last_read_windows.load(Ordering::Relaxed), 0);
        assert_eq!(HTTP_OTHER.read_windows_gt64k.load(Ordering::Relaxed), 0);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "loopback measurement; run alone with --ignored --nocapture"]
async fn compare_http_read_windows_after_upload() {
    let body_bytes = std::env::var("ISUREAL_HTTP_PROBE_BODY_BYTES")
        .map(|value| {
            value
                .parse::<usize>()
                .expect("probe body bytes must be a number")
        })
        .unwrap_or(4 * 1024 * 1024);
    assert!((1..=16 * 1024 * 1024).contains(&body_bytes));
    let body = Arc::new(vec![0x55; body_bytes]);
    // Alternate order to expose warmup effects; do not assert noisy speed ratios.
    for pair in [
        [None, Some(32768)],
        [Some(32768), None],
        [None, Some(32768)],
    ] {
        for chunk in pair {
            sample(chunk, 16, body.clone()).await;
        }
    }
}
