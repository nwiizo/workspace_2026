//! E677（asia1 の anon が走行中に約 500MB→2.2GB、山は inflight が 2 のとき）：増えた分が生存中の割り当てか、
//! mimalloc が抱えたまま返さない領域かを分ける。`ISUREAL_ALLOC_CENSUS=1` のときだけ、割り当ての大きさの区分ごとに
//! 生存中のバイト数を数える（有効にした後の増減。既定は数えず、割り当てごとの負担は不可分の読み 1 回）。
//! census の `alloc=` は区分ごとの MB で、合計と anon の差が割り当て器の手元に残る分。

use std::alloc::{GlobalAlloc, Layout};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};

const LIMITS: [usize; 8] = [
    64,
    256,
    1 << 10,
    4 << 10,
    16 << 10,
    64 << 10,
    256 << 10,
    1 << 20,
];
const LABELS: [&str; 9] = ["64", "256", "1k", "4k", "16k", "64k", "256k", "1m", "big"];

static ENABLED: AtomicBool = AtomicBool::new(false);

#[repr(align(64))]
struct Slot(AtomicI64);

static LIVE: [Slot; 9] = [const { Slot(AtomicI64::new(0)) }; 9];
/// E693（10 秒おきの census の間に anon +362MB・commit +744MB、alloc は -60MB）：行の間の一時的な山を拾うため、
/// 合計の生存バイトと、前の行からの最大（`alloc_max=`）を持つ
static TOTAL: Slot = Slot(AtomicI64::new(0));
static PEAK: Slot = Slot(AtomicI64::new(0));

/// 数え始める（`main` の最初に 1 回。計測を外したビルドでは何もしない）
pub fn enable_from_env() {
    if cfg!(feature = "measure") && std::env::var("ISUREAL_ALLOC_CENSUS").as_deref() == Ok("1") {
        ENABLED.store(true, Ordering::Relaxed);
    }
}

fn bucket(size: usize) -> usize {
    LIMITS
        .iter()
        .position(|limit| size <= *limit)
        .unwrap_or(LIMITS.len())
}

#[inline]
fn add(size: usize, delta: i64) {
    LIVE[bucket(size)].0.fetch_add(delta, Ordering::Relaxed);
    let total = TOTAL.0.fetch_add(delta, Ordering::Relaxed) + delta;
    if delta > 0 && total > PEAK.0.load(Ordering::Relaxed) {
        PEAK.0.fetch_max(total, Ordering::Relaxed);
    }
}

/// mimalloc に任せ、有効なときだけ大きさの区分ごとに増減を数える
pub struct CountingAlloc;

// SAFETY：確保・解放はすべて mimalloc へそのまま渡す。数えるのは原子的な加減だけで、割り当ては行わない
unsafe impl GlobalAlloc for CountingAlloc {
    #[inline]
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { mimalloc::MiMalloc.alloc(layout) };
        if !ptr.is_null() && ENABLED.load(Ordering::Relaxed) {
            add(layout.size(), layout.size() as i64);
        }
        ptr
    }

    #[inline]
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { mimalloc::MiMalloc.alloc_zeroed(layout) };
        if !ptr.is_null() && ENABLED.load(Ordering::Relaxed) {
            add(layout.size(), layout.size() as i64);
        }
        ptr
    }

    #[inline]
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        unsafe { mimalloc::MiMalloc.dealloc(ptr, layout) };
        if ENABLED.load(Ordering::Relaxed) {
            add(layout.size(), -(layout.size() as i64));
        }
    }

    #[inline]
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let new = unsafe { mimalloc::MiMalloc.realloc(ptr, layout, new_size) };
        if !new.is_null() && ENABLED.load(Ordering::Relaxed) {
            add(layout.size(), -(layout.size() as i64));
            add(new_size, new_size as i64);
        }
        new
    }
}

/// `alloc=合計/64:..,256:..,... alloc_max=..MB`（MB、有効にした後の増減なので負もあり得る。`alloc_max` は前の行からの
/// 合計の最大で、読むたびに今の合計へ戻す）。無効なら `alloc=-`
pub fn census() -> String {
    if !ENABLED.load(Ordering::Relaxed) {
        return "alloc=-".to_owned();
    }
    let values: Vec<i64> = LIVE
        .iter()
        .map(|slot| slot.0.load(Ordering::Relaxed))
        .collect();
    let parts: Vec<String> = LABELS
        .iter()
        .zip(&values)
        .map(|(label, bytes)| format!("{label}:{}", bytes >> 20))
        .collect();
    let peak = PEAK
        .0
        .swap(TOTAL.0.load(Ordering::Relaxed), Ordering::Relaxed);
    format!(
        "alloc={}MB/{} alloc_max={}MB",
        values.iter().sum::<i64>() >> 20,
        parts.join(","),
        peak >> 20
    )
}

#[cfg(test)]
mod tests;
