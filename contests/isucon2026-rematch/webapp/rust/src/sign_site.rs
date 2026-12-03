//! 手元の署名の計算（`sign_local`）の出どころの内訳。`measure` かつ `ISUREAL_SIGN_SITE=1` のときだけ記録する。
//! 要求の action（`create_post`・`get_feed` など）を task-local に持ち、計算した組ごとに
//! 「action / 画像の種類（new=UUIDv7 の新規・init=初期）/ exp（cur=今の刻み・stale=ほか）」の件数と所要を数え、
//! 1 秒ごとに 1 行 `sign_site action/kind/exp=件数/ms ...` を出す。
//! 非同期の外（spawn_blocking など）で計算した場合の action は `none`。応答・認可・DB の動作は変えない。
use std::collections::BTreeMap;
use std::future::Future;
use std::sync::{LazyLock, Mutex};
use std::time::Duration;

tokio::task_local! {
    static ACTION: &'static str;
}

static ENABLED: LazyLock<bool> = LazyLock::new(|| {
    cfg!(feature = "measure") && std::env::var("ISUREAL_SIGN_SITE").as_deref() == Ok("1")
});

type Key = (&'static str, &'static str, &'static str);
static COUNTS: LazyLock<Mutex<BTreeMap<Key, (u64, u64)>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

pub fn enabled() -> bool {
    *ENABLED
}

pub async fn scope<F: Future>(action: &'static str, future: F) -> F::Output {
    ACTION.scope(action, future).await
}

/// 手元で計算した 1 件を数える
pub fn record(image_id: u128, exp: i64, current_exp: i64, elapsed: Duration) {
    if !*ENABLED {
        return;
    }
    let action = ACTION.try_with(|action| *action).unwrap_or("none");
    let kind = if (image_id >> 76) & 0xf == 7 { "new" } else { "init" };
    let exp = if exp == current_exp { "cur" } else { "stale" };
    let mut counts = COUNTS.lock().unwrap();
    let entry = counts.entry((action, kind, exp)).or_default();
    entry.0 += 1;
    entry.1 += u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
}

pub fn spawn_reporter() {
    if !*ENABLED {
        return;
    }
    tokio::spawn(async {
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            let taken = std::mem::take(&mut *COUNTS.lock().unwrap());
            if taken.is_empty() {
                continue;
            }
            let mut line = String::from("sign_site");
            for ((action, kind, exp), (count, us)) in taken {
                use std::fmt::Write as _;
                let _ = write!(line, " {action}/{kind}/{exp}={count}/{}", us / 1000);
            }
            crate::logger::info(&line);
        }
    });
}
