//! 最終盤の asia1 のメモリの圧迫（main の依頼、E478・E481 で空き 53〜130MB・RSS 1.8〜2.2GB）：走行中に何が増えるかを
//! 推測でなく数で見る。`ISUREAL_MEMORY_CENSUS_SECS`（秒、未設定・0 で無効）の間隔で、RSS の内訳（/proc/self/status の
//! RssAnon・RssFile）と、主なキャッシュ・状態の件数を 1 行で記録する。本文・token・利用者の値は出さない。

pub mod alloc;
pub(crate) mod tasks;

/// 1 プロセスで 1 回だけ始める
pub fn start_from_env() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    // 計測を外したビルド（feature `measure` なし）では始めない
    if !cfg!(feature = "measure") {
        return;
    }
    let Some(secs) = std::env::var("ISUREAL_MEMORY_CENSUS_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|secs| *secs > 0)
    else {
        return;
    };
    STARTED.call_once(|| {
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(std::time::Duration::from_secs(secs));
            loop {
                interval.tick().await;
                crate::logger::warn(&line());
                crate::replica::report_stalled_requests();
            }
        });
    });
}

fn line() -> String {
    let (recent_len, recent_bytes) = crate::image_cache::recent_census();
    let state = crate::state::owner().map_or_else(|| "state=-".to_owned(), |state| state.census());
    format!(
        "memory census {} {} {} {} {} inflight={} tasks={} {} recent_bodies={recent_len}/{}MB signatures={} {} {state}",
        rss(),
        mimalloc(),
        alloc::census(),
        threads(),
        crate::export_api::census(),
        crate::replica::gate_holder_count(),
        tokio::runtime::Handle::try_current()
            .map_or(0, |handle| handle.metrics().num_alive_tasks()),
        tasks::snapshot(),
        recent_bytes >> 20,
        crate::image_signature::cache_entries(),
        crate::history_pack::census(),
    )
}

// mimalloc の C の本体（libmimalloc-sys が組み込む）が常に持つ関数。Rust の束縛は extended の機能にしか無いので、依存を足さずに宣言する
unsafe extern "C" {
    fn mi_process_info(
        elapsed_msecs: *mut usize,
        user_msecs: *mut usize,
        system_msecs: *mut usize,
        current_rss: *mut usize,
        peak_rss: *mut usize,
        current_commit: *mut usize,
        peak_commit: *mut usize,
        page_faults: *mut usize,
    );
}

/// E495 で anon が走行中に約 960MB 増え、census の集まりで説明できたのは約 370MB（recent_bodies・画像の索引）だけ。
/// commit は割り当て器が管理する領域で、生存中のオブジェクトの合計ではない。E498 では anon と tasks が減った後も
/// commit は 5031MB のままだった。RSS・キャッシュ・接続とタスクの生存数を合わせて読む。
fn mimalloc() -> String {
    let (mut current_commit, mut peak_commit) = (0_usize, 0_usize);
    // SAFETY：out-params はすべて null か有効な usize へのポインタ（mimalloc の mi_process_info の決まり）
    unsafe {
        mi_process_info(
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut current_commit,
            &mut peak_commit,
            std::ptr::null_mut(),
        );
    }
    format!(
        "mi_commit={}MB mi_peak_commit={}MB",
        current_commit >> 20,
        peak_commit >> 20
    )
}

/// E671（最終盤の 10 秒で mi_commit が 2.28→3.55GB、増えた anon の約 1GB は census の集まりに出ない）：
/// スレッド名ごとの生存数（多い順）。実行系の worker の数は固定なので、同じ名前の増え分が spawn_blocking のスレッド
/// （pack の pread・export の zip）で、mimalloc はスレッドごとに領域を持つ。読めなければ `threads=-`
fn threads() -> String {
    let Ok(entries) = std::fs::read_dir("/proc/self/task") else {
        return "threads=-".to_owned();
    };
    let mut counts = std::collections::BTreeMap::<String, usize>::new();
    let mut total = 0_usize;
    for entry in entries.flatten() {
        let Ok(comm) = std::fs::read_to_string(entry.path().join("comm")) else {
            continue;
        };
        total += 1;
        *counts.entry(comm.trim().to_owned()).or_default() += 1;
    }
    let mut counts: Vec<_> = counts.into_iter().collect();
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let top: Vec<String> = counts
        .iter()
        .take(6)
        .map(|(name, count)| format!("{}:{count}", name.replace(' ', "_")))
        .collect();
    format!("threads={total}/{}", top.join(","))
}

/// /proc/self/status の VmRSS・RssAnon・RssFile（MB）。読めなければ `rss=-`
fn rss() -> String {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return "rss=-".to_owned();
    };
    let field = |name: &str| {
        status
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|rest| rest.split_whitespace().next()?.parse::<u64>().ok())
            .map_or_else(|| "-".to_owned(), |kib| (kib >> 10).to_string())
    };
    format!(
        "rss={}MB anon={}MB file={}MB",
        field("VmRSS:"),
        field("RssAnon:"),
        field("RssFile:")
    )
}

#[cfg(test)]
mod tests;
