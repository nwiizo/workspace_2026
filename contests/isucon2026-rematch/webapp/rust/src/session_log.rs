//! I3（延長戦の追加 2 時間）：ログイン・ログアウトのセッションを、状態の持ち主（asia1）の追記ログに書く。
//!
//! 従来はログインごとに asia2 の PG で関数 1 回（利用者の行ロック→古いセッションの無効化→INSERT→COMMIT）と
//! 読み直しの SELECT を行い、asia の DB プールと asia2 の WAL の書き出しを使っていた（1 走行 約 17,000 回）。
//! ここでは 1 行を追記し、同期用のスレッドが数 ms ぶんをまとめて fdatasync してから応答する（耐久性は従来と同じく
//! 応答の前に確定する）。起動時は PG の有効なセッション（初期データ）にこのログを順に重ねて読み直し、
//! initialize ではログを空にする（PG の初期データに戻る）。
//!
//! 有効にするのは `ISUREAL_SESSION_LOG`（ファイルのパス）があり、asia2 へ中継するときの署名の鍵
//! （`ISUREAL_BLOB_KEY`）があるときだけ。asia2 は PG の login_sessions でなく、asia1 が検証して署名した
//! ヘッダーでセッションを受け取る（session.rs の relay_*）。

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::sync::watch;

use crate::logger;

mod file;
use file::LogFile;

/// ログの 1 行
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Record {
    /// Durable dataset identity. Changes only on initialize, not on restart.
    Generation(String),
    /// Pin the session owner before the user's first region change.
    Authority { user_id: String, region: String },
    /// その利用者の有効なセッションを、このセッション 1 つに置き換える（従来の関数の「古いセッションの無効化→挿入」）
    Login {
        user_id: String,
        token_hash: String,
        created_at: DateTime<Utc>,
    },
    /// そのセッションだけを無効にする
    Logout { user_id: String, token_hash: String },
}

impl Record {
    fn encode(&self) -> String {
        match self {
            Record::Generation(generation) => format!("G\t{generation}\n"),
            Record::Authority { user_id, region } => format!("A\t{user_id}\t{region}\n"),
            Record::Login {
                user_id,
                token_hash,
                created_at,
            } => format!(
                "L\t{user_id}\t{token_hash}\t{}\n",
                created_at.timestamp_micros()
            ),
            Record::Logout {
                user_id,
                token_hash,
            } => format!("O\t{user_id}\t{token_hash}\n"),
        }
    }

    /// 改行で終わる完全な行だけを受け付ける（fdatasync の前に落ちた書きかけの行は、応答していないので捨てる）
    fn decode(line: &[u8]) -> Option<Record> {
        let line = std::str::from_utf8(line.strip_suffix(b"\n")?).ok()?;
        let mut fields = line.split('\t');
        let kind = fields.next()?;
        if kind == "G" {
            let generation = fields.next()?;
            let parsed = uuid::Uuid::parse_str(generation).ok()?;
            return (parsed.to_string() == generation && fields.next().is_none())
                .then(|| Record::Generation(generation.to_owned()));
        }
        let user_id = fields.next().filter(|s| !s.is_empty())?.to_owned();
        let token_hash = fields.next().filter(|s| !s.is_empty())?.to_owned();
        let record = match kind {
            "A" if matches!(token_hash.as_str(), "asia" | "europe" | "america") => {
                Record::Authority {
                    user_id,
                    region: token_hash,
                }
            }
            "L" => Record::Login {
                user_id,
                token_hash,
                created_at: DateTime::from_timestamp_micros(fields.next()?.parse().ok()?)?,
            },
            "O" => Record::Logout {
                user_id,
                token_hash,
            },
            _ => return None,
        };
        fields.next().is_none().then_some(record)
    }
}

#[derive(Clone, Copy)]
struct Synced {
    seq: u64,
    failed: bool,
}

struct Pending {
    file: LogFile,
    written: u64,
    generation: Option<String>,
    generation_seq: u64,
}

struct Shared {
    pending: Mutex<Pending>,
    wake: Condvar,
}

pub struct SessionLog {
    path: PathBuf,
    shared: Arc<Shared>,
    synced: watch::Receiver<Synced>,
}

/// The caller may release its per-user lock after publishing the record, but
/// must await this ticket before acknowledging the write. It belongs to one log.
#[must_use = "wait for durability before returning success"]
pub(crate) struct PendingSync<'a> {
    log: &'a SessionLog,
    seq: u64,
    generation: Option<String>,
}

impl PendingSync<'_> {
    pub(crate) async fn wait(self) -> Result<(), crate::api_error::Error> {
        let mut synced = self.log.synced.clone();
        let state = synced
            .wait_for(|s| s.seq >= self.seq || s.failed)
            .await
            .map_err(anyhow::Error::from)?;
        if state.seq < self.seq {
            return Err(anyhow::anyhow!("session log fdatasync failed").into());
        }
        if let Some(generation) = self.generation {
            let mut pending = self.log.shared.pending.lock().unwrap();
            if self.seq > pending.generation_seq {
                pending.generation = Some(generation);
                pending.generation_seq = self.seq;
            }
        }
        Ok(())
    }
}

impl SessionLog {
    pub(crate) fn open(path: PathBuf, group_delay: Duration) -> io::Result<SessionLog> {
        let reserve_bytes = std::env::var("ISUREAL_SESSION_LOG_PREALLOC_MB")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0)
            .min(256)
            * 1024
            * 1024;
        Self::open_with_reserve(path, group_delay, reserve_bytes)
    }

    fn open_with_reserve(
        path: PathBuf,
        group_delay: Duration,
        reserve_bytes: u64,
    ) -> io::Result<SessionLog> {
        let (file, generation) = LogFile::open(&path, reserve_bytes)?;
        let sync_file = file.file.try_clone()?;
        let shared = Arc::new(Shared {
            pending: Mutex::new(Pending {
                file,
                written: 0,
                generation,
                generation_seq: 0,
            }),
            wake: Condvar::new(),
        });
        let (sender, synced) = watch::channel(Synced {
            seq: 0,
            failed: false,
        });
        let thread_shared = shared.clone();
        std::thread::Builder::new()
            .name("session-log-sync".to_owned())
            .spawn(move || sync_loop(&thread_shared, &sync_file, &sender, group_delay))?;
        Ok(SessionLog {
            path,
            shared,
            synced,
        })
    }

    /// 1 行を追記し、fdatasync で確定するまで待つ
    pub async fn append(&self, record: &Record) -> Result<(), crate::api_error::Error> {
        self.append_pending(record)?.wait().await
    }

    /// Write a complete record in order, without waiting for group fdatasync.
    /// Keep the caller's ordering lock through the matching memory update.
    pub(crate) fn append_pending(
        &self,
        record: &Record,
    ) -> Result<PendingSync<'_>, crate::api_error::Error> {
        let line = record.encode();
        let seq = {
            let mut pending = self.shared.pending.lock().unwrap();
            pending
                .file
                .append(line.as_bytes())
                .map_err(anyhow::Error::from)?;
            pending.written += 1;
            self.shared.wake.notify_one();
            pending.written
        };
        Ok(PendingSync {
            log: self,
            seq,
            generation: match record {
                Record::Generation(generation) => Some(generation.clone()),
                _ => None,
            },
        })
    }

    /// initialize：PG の初期データに戻すので、ログを空にする（ログイン・ログアウトは状態の読み直しのロックで止まっている）
    pub fn truncate(&self) -> io::Result<()> {
        let mut pending = self.shared.pending.lock().unwrap();
        pending.file.reset()?;
        pending.generation = None;
        pending.generation_seq = pending.written;
        Ok(())
    }

    pub(crate) fn generation(&self) -> Option<String> {
        self.shared.pending.lock().unwrap().generation.clone()
    }

    pub(crate) async fn ensure_generation(&self) -> Result<String, crate::api_error::Error> {
        if let Some(generation) = self.generation() {
            return Ok(generation);
        }
        let generation = uuid::Uuid::new_v4().to_string();
        self.append(&Record::Generation(generation.clone())).await?;
        Ok(generation)
    }

    /// 起動時・initialize の後：ログを先頭から順に渡す
    pub fn replay(&self, mut apply: impl FnMut(Record)) -> io::Result<usize> {
        let pending = self.shared.pending.lock().unwrap();
        let mut reader = BufReader::new(File::open(&self.path)?.take(pending.file.end));
        let mut line = Vec::new();
        let mut count = 0;
        loop {
            line.clear();
            if reader.read_until(b'\n', &mut line)? == 0 {
                return Ok(count);
            }
            if let Some(record) = Record::decode(&line) {
                apply(record);
                count += 1;
            }
        }
    }
}

fn sync_loop(shared: &Shared, file: &File, sender: &watch::Sender<Synced>, group_delay: Duration) {
    let mut synced = 0;
    loop {
        {
            let mut pending = shared.pending.lock().unwrap();
            while pending.written == synced {
                pending = shared.wake.wait(pending).unwrap();
            }
        }
        // 最初の未確定の行を見てから少し待ち、その間の行をまとめて 1 回の fdatasync で確定する
        if !group_delay.is_zero() {
            std::thread::sleep(group_delay);
        }
        let target = shared.pending.lock().unwrap().written;
        let result = {
            let _timer = crate::phase::SESSION_LOG_SYNC_IO.timer();
            file.sync_data()
        };
        match result {
            Ok(()) => {
                synced = target;
                sender.send_replace(Synced {
                    seq: target,
                    failed: false,
                });
            }
            Err(err) => {
                logger::error("session log fdatasync failed", &anyhow::Error::from(err));
                sender.send_replace(Synced {
                    seq: synced,
                    failed: true,
                });
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

static LOG: LazyLock<Option<SessionLog>> = LazyLock::new(|| {
    let path = std::env::var_os("ISUREAL_SESSION_LOG").map(PathBuf::from)?;
    if crate::session::relay_key().is_none() {
        logger::warn(
            "ISUREAL_SESSION_LOG needs ISUREAL_BLOB_KEY (asia2 verifies relayed sessions with it)",
        );
        return None;
    }
    let delay = std::env::var("ISUREAL_SESSION_LOG_DELAY_US")
        .ok()
        .and_then(|value| value.parse().ok())
        .map_or(Duration::from_micros(1500), Duration::from_micros);
    match SessionLog::open(path, delay) {
        Ok(log) => Some(log),
        Err(err) => {
            logger::error("failed to open session log", &anyhow::Error::from(err));
            None
        }
    }
});

/// 有効ならログ（状態の持ち主のプロセスだけが使う）
pub fn log() -> Option<&'static SessionLog> {
    LOG.as_ref()
}

#[cfg(test)]
mod tests;
