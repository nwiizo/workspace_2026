//! E687（最終盤の 20 秒で threads 74→147、alloc はほぼ一定のまま anon +640MB・mi_commit +1.4GB）：pack の pread を
//! `spawn_blocking` で回すと、枠（`ISUREAL_IMAGE_PACK_READ_CONCURRENCY`）は閉包の中で返るため、次の要求は空いたスレッドが
//! 待機に戻る前に `spawn_blocking` を呼び、tokio は新しいスレッドを作る。スレッドが入れ替わるたびに mimalloc の領域が増える。
//! `ISUREAL_IMAGE_PACK_READ_THREADS`（未設定・0 で無効＝従来）で、pack の pread を固定本数の専用スレッドで受ける。
//! 本数が同時に読む数の上限を兼ねる（有効の間は枠を使わない）。要求が途中で切れても、受け付けた読みは最後まで行う。
//! 撤回は env を外す

use std::sync::mpsc;
use std::sync::{LazyLock, Mutex};
use std::time::Instant;

use crate::logger;

type Job = Box<dyn FnOnce() + Send>;

pub struct Threads {
    sender: Mutex<mpsc::Sender<Job>>,
}

static THREADS: LazyLock<Option<Threads>> = LazyLock::new(|| {
    let count = std::env::var("ISUREAL_IMAGE_PACK_READ_THREADS")
        .ok()
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|count| *count > 0)?;
    match Threads::spawn(count) {
        Ok(threads) => {
            logger::info(&format!("image pack read threads: {count}"));
            Some(threads)
        }
        Err(err) => {
            logger::error("image pack read threads failed", &err);
            None
        }
    }
});

pub fn configured() -> Option<&'static Threads> {
    THREADS.as_ref()
}

impl Threads {
    fn spawn(count: usize) -> std::io::Result<Self> {
        let (sender, receiver) = mpsc::channel::<Job>();
        let receiver = std::sync::Arc::new(Mutex::new(receiver));
        for i in 0..count {
            let receiver = std::sync::Arc::clone(&receiver);
            std::thread::Builder::new()
                .name(format!("pack-read-{i}"))
                .spawn(move || {
                    loop {
                        let job = match receiver.lock() {
                            Ok(receiver) => receiver.recv(),
                            Err(_) => return,
                        };
                        match job {
                            Ok(job) => job(),
                            Err(_) => return,
                        }
                    }
                })?;
        }
        Ok(Self {
            sender: Mutex::new(sender),
        })
    }

    /// `work` を専用スレッドで実行して結果を返す。待ち（受付から実行の開始まで）は `image_pack_read_wait` に記録する。
    /// スレッドが無い（送れない・結果が来ない）ときは None
    pub async fn run<T, F>(&self, work: F) -> Option<T>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        let (reply, result) = tokio::sync::oneshot::channel();
        let queued = Instant::now();
        let job: Job = Box::new(move || {
            crate::phase::IMAGE_PACK_READ_WAIT.since(queued);
            let _ = reply.send(work());
        });
        self.sender.lock().ok()?.send(job).ok()?;
        result.await.ok()
    }
}

#[cfg(test)]
mod tests;
