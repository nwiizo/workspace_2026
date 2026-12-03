//! M0（B の再挑戦の条件、RjAWmQ/implc-b-retry-conditions.md）：状態のロックを待った時間だけを段階時間に出す。
//!
//! すぐ取れたロックは何も記録しない（try の 1 回だけ）。待たされたときだけ時刻を読んで記録するので、計測ありの
//! ビルドでも普段の負担は増えない。計測なしのビルド（feature `measure` なし）は従来の lock をそのまま呼ぶ。
//! 呼び出し側は `.read()`・`.write()` のまま変えない（std の RwLock は中身を Deref で返すガードで包む。tokio は同じ型）。
//!
//! M0b（main 依頼：asia1 の読みの待ち 36,850 回・合計 18 秒の元）：`ISUREAL_LOCK_TRACE_US`（µs、未設定なら無効）を
//! 設定したときだけ、std の RwLock を取った時刻と呼び出し元（`#[track_caller]` のファイル・行）を覚え、しきい値以上
//! 持った回だけを呼び出し元ごとに数える。毎秒の段階時間の行の後に `lock_hold` の行で、合計の多い順に出す。
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::panic::Location;
use std::sync::{
    LazyLock, LockResult, Mutex, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard,
    TryLockError,
};
use std::time::{Duration, Instant};

use crate::phase::Phase;

/// 保持時間を数えるしきい値（`ISUREAL_LOCK_TRACE_US`）。計測なしのビルドと未設定では None
static TRACE_MIN: LazyLock<Option<Duration>> = LazyLock::new(|| {
    if !cfg!(feature = "measure") {
        return None;
    }
    std::env::var("ISUREAL_LOCK_TRACE_US")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .map(Duration::from_micros)
});

type Site = (bool, &'static Location<'static>);
/// (書きか, 呼び出し元) → (回数, 合計 µs, 最大 µs)。しきい値以上の回だけなので件数は少ない
type Holds = HashMap<Site, (u64, u64, u64)>;
static HOLDS: LazyLock<Mutex<Holds>> = LazyLock::new(|| Mutex::new(HashMap::new()));

fn trace_start() -> Option<Instant> {
    TRACE_MIN.is_some().then(Instant::now)
}

/// ロックを放した後に呼ぶ（記録の Mutex を状態のロックの中で取らない）
fn record_hold(write: bool, site: &'static Location<'static>, started: Option<Instant>) {
    let (Some(started), Some(min)) = (started, *TRACE_MIN) else {
        return;
    };
    let held = started.elapsed();
    if held < min {
        return;
    }
    add_hold(
        &mut HOLDS.lock().unwrap_or_else(PoisonError::into_inner),
        (write, site),
        held,
    );
}

fn add_hold(holds: &mut Holds, site: Site, held: Duration) {
    let us = u64::try_from(held.as_micros()).unwrap_or(u64::MAX);
    let entry = holds.entry(site).or_insert((0, 0, 0));
    entry.0 += 1;
    entry.1 = entry.1.saturating_add(us);
    entry.2 = entry.2.max(us);
}

/// 毎秒の報告：`lock_hold w@src/state.rs:1453=回数/平均ms/最大ms ...`（合計の多い順に 12 件）。無ければ None
pub(crate) fn hold_line() -> Option<String> {
    TRACE_MIN.as_ref()?;
    format_holds(std::mem::take(
        &mut *HOLDS.lock().unwrap_or_else(PoisonError::into_inner),
    ))
}

fn format_holds(holds: Holds) -> Option<String> {
    if holds.is_empty() {
        return None;
    }
    let mut rows: Vec<_> = holds.into_iter().collect();
    rows.sort_unstable_by_key(|(_, (_, total, _))| std::cmp::Reverse(*total));
    let mut line = String::from("lock_hold");
    for ((write, site), (count, total, max)) in rows.into_iter().take(12) {
        line.push_str(&format!(
            " {}@{}:{}={}/{:.1}/{:.1}",
            if write { "w" } else { "r" },
            site.file(),
            site.line(),
            count,
            total as f64 / count as f64 / 1000.0,
            max as f64 / 1000.0
        ));
    }
    Some(line)
}

pub(crate) struct TimedRwLock<T> {
    lock: RwLock<T>,
    read_wait: &'static Phase,
    write_wait: &'static Phase,
}

/// 読みのガード。Deref で中身を返し、放したときに（有効なら）保持時間を呼び出し元へ記録する
pub(crate) struct TimedReadGuard<'a, T> {
    guard: Option<RwLockReadGuard<'a, T>>,
    started: Option<Instant>,
    site: &'static Location<'static>,
}

impl<T> Deref for TimedReadGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.guard.as_deref().expect("held until drop")
    }
}

impl<T> Drop for TimedReadGuard<'_, T> {
    fn drop(&mut self) {
        drop(self.guard.take());
        record_hold(false, self.site, self.started);
    }
}

/// 書きのガード。Deref・DerefMut で中身を返し、放したときに（有効なら）保持時間を呼び出し元へ記録する
pub(crate) struct TimedWriteGuard<'a, T> {
    guard: Option<RwLockWriteGuard<'a, T>>,
    started: Option<Instant>,
    site: &'static Location<'static>,
}

impl<T> Deref for TimedWriteGuard<'_, T> {
    type Target = T;
    fn deref(&self) -> &T {
        self.guard.as_deref().expect("held until drop")
    }
}

impl<T> DerefMut for TimedWriteGuard<'_, T> {
    fn deref_mut(&mut self) -> &mut T {
        self.guard.as_deref_mut().expect("held until drop")
    }
}

impl<T> Drop for TimedWriteGuard<'_, T> {
    fn drop(&mut self) {
        drop(self.guard.take());
        record_hold(true, self.site, self.started);
    }
}

/// 毒（poison）の状態は従来どおり呼び出し側の unwrap へ渡す
fn wrap<G, W>(result: LockResult<G>, make: impl FnOnce(G) -> W) -> LockResult<W> {
    match result {
        Ok(guard) => Ok(make(guard)),
        Err(poisoned) => Err(PoisonError::new(make(poisoned.into_inner()))),
    }
}

impl<T> TimedRwLock<T> {
    pub(crate) const fn new(
        value: T,
        read_wait: &'static Phase,
        write_wait: &'static Phase,
    ) -> Self {
        Self {
            lock: RwLock::new(value),
            read_wait,
            write_wait,
        }
    }

    #[track_caller]
    pub(crate) fn read(&self) -> LockResult<TimedReadGuard<'_, T>> {
        let site = Location::caller();
        let result = if !cfg!(feature = "measure") {
            self.lock.read()
        } else {
            match self.lock.try_read() {
                Ok(guard) => Ok(guard),
                Err(TryLockError::Poisoned(err)) => Err(err),
                Err(TryLockError::WouldBlock) => {
                    let started = Instant::now();
                    let guard = self.lock.read();
                    self.read_wait.since(started);
                    guard
                }
            }
        };
        let started = trace_start();
        wrap(result, |guard| TimedReadGuard {
            guard: Some(guard),
            started,
            site,
        })
    }

    #[track_caller]
    pub(crate) fn write(&self) -> LockResult<TimedWriteGuard<'_, T>> {
        let site = Location::caller();
        let result = if !cfg!(feature = "measure") {
            self.lock.write()
        } else {
            match self.lock.try_write() {
                Ok(guard) => Ok(guard),
                Err(TryLockError::Poisoned(err)) => Err(err),
                Err(TryLockError::WouldBlock) => {
                    let started = Instant::now();
                    let guard = self.lock.write();
                    self.write_wait.since(started);
                    guard
                }
            }
        };
        let started = trace_start();
        wrap(result, |guard| TimedWriteGuard {
            guard: Some(guard),
            started,
            site,
        })
    }
}

pub(crate) struct TimedAsyncRwLock<T> {
    lock: tokio::sync::RwLock<T>,
    read_wait: &'static Phase,
    write_wait: &'static Phase,
}

impl<T> TimedAsyncRwLock<T> {
    pub(crate) fn new(value: T, read_wait: &'static Phase, write_wait: &'static Phase) -> Self {
        Self {
            lock: tokio::sync::RwLock::new(value),
            read_wait,
            write_wait,
        }
    }

    /// 待たない読み（見張り用）。待たないので記録もしない
    pub(crate) fn try_read(
        &self,
    ) -> Result<tokio::sync::RwLockReadGuard<'_, T>, tokio::sync::TryLockError> {
        self.lock.try_read()
    }

    pub(crate) async fn read(&self) -> tokio::sync::RwLockReadGuard<'_, T> {
        if cfg!(feature = "measure") {
            if let Ok(guard) = self.lock.try_read() {
                return guard;
            }
            let started = Instant::now();
            let guard = self.lock.read().await;
            self.read_wait.since(started);
            return guard;
        }
        self.lock.read().await
    }

    pub(crate) async fn write(&self) -> tokio::sync::RwLockWriteGuard<'_, T> {
        if cfg!(feature = "measure") {
            if let Ok(guard) = self.lock.try_write() {
                return guard;
            }
            let started = Instant::now();
            let guard = self.lock.write().await;
            self.write_wait.since(started);
            return guard;
        }
        self.lock.write().await
    }
}

#[cfg(test)]
mod tests;
