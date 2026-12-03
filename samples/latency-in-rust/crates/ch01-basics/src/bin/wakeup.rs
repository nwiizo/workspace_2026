//! How quickly an idle thread notices new work when it busy-polls versus when
//! it sleeps, and the CPU time each approach burns (section 1.6).
//!
//! ```sh
//! cargo run --release -p ch01-basics --bin wakeup -- --samples 2000 --interval-us 1000
//! ```

use std::error::Error;
use std::hint::spin_loop;
use std::io;
use std::mem::MaybeUninit;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use latency_measure::{Summary, clock_resolution, flag, format_duration};

#[derive(Debug, Clone, Copy)]
enum Mode {
    /// The consumer spins on an atomic until the producer publishes a timestamp.
    Spin,
    /// The consumer parks; the producer stores a timestamp and unparks it.
    Park,
    /// The consumer blocks in `mpsc::Receiver::recv`.
    Channel,
}

fn main() -> Result<(), Box<dyn Error>> {
    let samples: usize = flag("samples", 2_000)?;
    let interval = Duration::from_micros(flag("interval-us", 1_000)?);

    if let Some(resolution) = clock_resolution(1_000) {
        println!("Instant resolution: {}", format_duration(resolution));
    }
    println!("samples={samples} interval={}", format_duration(interval));

    for mode in [Mode::Spin, Mode::Park, Mode::Channel] {
        let cpu_before = cpu_time()?;
        let started = Instant::now();
        let latencies = run(mode, samples, interval);
        let wall = started.elapsed();
        let cpu = cpu_time()?.saturating_sub(cpu_before);
        let summary = Summary::from_samples(&latencies).ok_or("no samples were recorded")?;
        println!(
            "{:<8} {summary}\n         cpu={} wall={} cpu/wall={:.2}",
            format!("{mode:?}"),
            format_duration(cpu),
            format_duration(wall),
            cpu.as_secs_f64() / wall.as_secs_f64(),
        );
    }
    Ok(())
}

/// Producer publishes `samples` timestamps `interval` apart; returns the
/// consumer-side delay for each one.
fn run(mode: Mode, samples: usize, interval: Duration) -> Vec<Duration> {
    match mode {
        Mode::Spin | Mode::Park => run_atomic(mode, samples, interval),
        Mode::Channel => run_channel(samples, interval),
    }
}

fn run_atomic(mode: Mode, samples: usize, interval: Duration) -> Vec<Duration> {
    let base = Instant::now();
    let now_nanos = || u64::try_from(base.elapsed().as_nanos()).unwrap_or(u64::MAX);
    // 0 means "nothing published yet"; every published stamp is later than base.
    let slot = AtomicU64::new(0);
    thread::scope(|scope| {
        let consumer = scope.spawn(|| {
            let mut seen = 0;
            let mut delays = Vec::with_capacity(samples);
            while delays.len() < samples {
                let stamp = slot.load(Ordering::Acquire);
                if stamp != seen {
                    delays.push(Duration::from_nanos(now_nanos().saturating_sub(stamp)));
                    seen = stamp;
                } else if matches!(mode, Mode::Park) {
                    // An unpark issued before this call leaves a token, so no wakeup is lost.
                    thread::park();
                } else {
                    spin_loop();
                }
            }
            delays
        });
        for _ in 0..samples {
            thread::sleep(interval);
            slot.store(now_nanos().max(1), Ordering::Release);
            if matches!(mode, Mode::Park) {
                consumer.thread().unpark();
            }
        }
        consumer.join().unwrap_or_default()
    })
}

fn run_channel(samples: usize, interval: Duration) -> Vec<Duration> {
    let (sender, receiver) = mpsc::channel::<Instant>();
    let consumer = thread::spawn(move || {
        receiver
            .iter()
            .map(|sent| sent.elapsed())
            .collect::<Vec<_>>()
    });
    for _ in 0..samples {
        thread::sleep(interval);
        if sender.send(Instant::now()).is_err() {
            break;
        }
    }
    drop(sender);
    consumer.join().unwrap_or_default()
}

/// User plus system CPU time consumed by this process so far.
fn cpu_time() -> io::Result<Duration> {
    let mut usage = MaybeUninit::<libc::rusage>::zeroed();
    // SAFETY: RUSAGE_SELF is a valid target and the pointer refers to writable
    // storage large enough for one `rusage`.
    let status = unsafe { libc::getrusage(libc::RUSAGE_SELF, usage.as_mut_ptr()) };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `rusage` is plain integers, so the zeroed value is already valid,
    // and getrusage succeeded in filling it.
    let usage = unsafe { usage.assume_init() };
    Ok(timeval(usage.ru_utime) + timeval(usage.ru_stime))
}

fn timeval(value: libc::timeval) -> Duration {
    let seconds = u64::try_from(value.tv_sec).unwrap_or(0);
    let micros = u64::try_from(value.tv_usec).unwrap_or(0);
    Duration::from_secs(seconds) + Duration::from_micros(micros)
}
