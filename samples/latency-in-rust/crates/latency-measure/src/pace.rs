//! Timing helpers for load generators that send at fixed intervals.

use std::hint::spin_loop;
use std::thread;
use std::time::{Duration, Instant};

/// Sleeps close to `deadline`, then spins for the remainder.
///
/// `thread::sleep` on macOS overshoots more for longer sleeps. A load
/// generator that slept until 200 µs before each send, one send every 10 ms,
/// sent a median 2.7 ms late because the 200 µs of spinning could not absorb
/// the overshoot. Sleeping half of the remaining time per step keeps each
/// overshoot short of the deadline as long as it stays under half the
/// requested sleep; the last stretch is spent spinning on one busy core.
pub fn sleep_until(deadline: Instant) {
    const SPIN_WINDOW: Duration = Duration::from_micros(200);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining <= SPIN_WINDOW {
            break;
        }
        thread::sleep(remaining / 2);
    }
    while Instant::now() < deadline {
        spin_loop();
    }
}

/// Smallest non-zero step observed between consecutive `Instant::now()` calls.
///
/// On Apple silicon the monotonic clock ticks at 24 MHz, so this is about
/// 41.7 ns; differences shorter than one tick read as zero.
pub fn clock_resolution(attempts: usize) -> Option<Duration> {
    let mut smallest: Option<Duration> = None;
    for _ in 0..attempts {
        let start = Instant::now();
        let mut now = Instant::now();
        while now == start {
            now = Instant::now();
        }
        let step = now - start;
        smallest = Some(smallest.map_or(step, |current| current.min(step)));
    }
    smallest
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sleep_until_does_not_return_early() {
        let deadline = Instant::now() + Duration::from_millis(2);
        sleep_until(deadline);
        assert!(Instant::now() >= deadline);
    }

    #[test]
    fn sleep_until_keeps_a_10ms_schedule() {
        // Regression: sleeping until 200 µs before a 10 ms deadline, then
        // spinning, returned a median 2.7 ms late on macOS. The median of five
        // runs tolerates one scheduling hiccup on a busy machine.
        let mut lateness: Vec<Duration> = (0..5)
            .map(|_| {
                let deadline = Instant::now() + Duration::from_millis(10);
                sleep_until(deadline);
                Instant::now() - deadline
            })
            .collect();
        lateness.sort_unstable();
        assert!(lateness[2] < Duration::from_micros(500), "{lateness:?}");
    }

    #[test]
    fn clock_resolution_is_positive() {
        let resolution = clock_resolution(100).expect("attempts > 0");
        assert!(resolution > Duration::ZERO);
        assert!(resolution < Duration::from_millis(1));
    }
}
