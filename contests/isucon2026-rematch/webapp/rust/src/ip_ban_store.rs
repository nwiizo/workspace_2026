//! IP BANのDBスナップショット。HTTP middlewareやHandlerContextには依存しない。
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};
use sqlx::PgPool;

use crate::api_error::Error;

const IP_BAN_RELOAD_INTERVAL: Duration = Duration::from_millis(200);
/// E527：これより古い一覧では判定しない（要求の中で読み直し、読めなければエラー）。
/// E534：1 秒に戻す（自動の見直しの指摘：古い一覧で通す時間を延ばさない）。E528 の遅れ（memory の応答 0.002→0.06〜0.09 秒）は
/// 専用の接続と、古すぎるときのその場の読み直しを 1 本にした E532 の修正で防ぐ
const IP_BAN_STALE_LIMIT: Duration = Duration::from_secs(1);
/// E527：背景の読み直しの上限（E532：0.8→3 秒）
const IP_BAN_RELOAD_TIMEOUT: Duration = Duration::from_secs(3);
/// E532：一覧の読み込み専用の接続（一覧ごとに 1 本、渡された DB と同じ接続先。地域のプールの混雑に左右されない）
const IP_BAN_DB_CONNS: u32 = 1;

fn ban_db(cell: &std::sync::OnceLock<PgPool>, db: &PgPool) -> PgPool {
    cell.get_or_init(|| {
        sqlx::postgres::PgPoolOptions::new()
            .test_before_acquire(false)
            .max_connections(IP_BAN_DB_CONNS)
            .connect_lazy_with((*db.connect_options()).clone())
    })
    .clone()
}

/// 背景の読み直しの印。panic・中断でも drop で戻す
struct ReloadingFlag<'a>(&'a std::sync::atomic::AtomicBool);

impl Drop for ReloadingFlag<'_> {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::Release);
    }
}

#[derive(Default)]
pub struct IpBanList {
    shared: Arc<Shared>,
}

#[derive(Default)]
struct Shared {
    reloading: std::sync::atomic::AtomicBool,
    // E532：古すぎる一覧のその場の読み直しは 1 本だけ（ほかの要求はその結果を待って使う）
    inline: tokio::sync::Mutex<()>,
    // E532：この一覧の読み込み専用の接続
    ban_db: std::sync::OnceLock<PgPool>,
    snapshot: RwLock<Option<Arc<IpBanSnapshot>>>,
}

struct IpBanSnapshot {
    loaded_at: Instant,
    bans: HashMap<String, DateTime<Utc>>,
}

#[derive(sqlx::FromRow)]
struct IpBan {
    ip: String,
    banned_until: DateTime<Utc>,
}

impl IpBanList {
    #[cfg(test)]
    pub(crate) fn set_test_snapshot(&self, bans: HashMap<String, DateTime<Utc>>) {
        *self.shared.snapshot.write().unwrap() = Some(Arc::new(IpBanSnapshot {
            loaded_at: Instant::now(),
            bans,
        }));
    }

    /// E527（E523 の asia1：CPU が埋まる 5 日目・最終日に、読み直しに当たった要求が DB の往復と接続の取得を待っていた）：
    /// 一覧が 200ms〜1 秒古いときだけ読み直しを背景に回し、この要求は手元の一覧で判定する。
    /// 一覧が無い・1 秒より古い（背景の読み直しが失敗し続けている）ときは、従来どおりこの要求で読み、読めなければ
    /// エラーにする（古い一覧で通さない）。背景の読み直しは時間切れ付きで、印は drop で必ず戻す
    pub async fn banned(&self, db: &PgPool, ip: &str) -> Result<bool, Error> {
        let shared = &self.shared;
        let mut snapshot = shared.snapshot.read().unwrap().clone();
        let age = snapshot.as_ref().map(|current| current.loaded_at.elapsed());
        match age {
            Some(age) if age < IP_BAN_RELOAD_INTERVAL => {}
            Some(age) if age < IP_BAN_STALE_LIMIT => {
                // 読み直しは 1 本だけ（終わったら印を戻す。失敗したら次の要求でもう一度）
                if !shared
                    .reloading
                    .swap(true, std::sync::atomic::Ordering::AcqRel)
                {
                    let (shared, db) = (self.shared.clone(), ban_db(&shared.ban_db, db));
                    tokio::spawn(async move {
                        let _reloading = ReloadingFlag(&shared.reloading);
                        let loaded =
                            tokio::time::timeout(IP_BAN_RELOAD_TIMEOUT, load_ip_bans(&db)).await;
                        if let Ok(Ok(loaded)) = loaded {
                            *shared.snapshot.write().unwrap() = Some(Arc::new(loaded));
                        }
                    });
                }
            }
            _ => {
                let _inline = shared.inline.lock().await;
                let current = shared.snapshot.read().unwrap().clone();
                match current.filter(|current| current.loaded_at.elapsed() < IP_BAN_STALE_LIMIT) {
                    Some(current) => snapshot = Some(current),
                    None => {
                        let loaded = Arc::new(load_ip_bans(&ban_db(&shared.ban_db, db)).await?);
                        *shared.snapshot.write().unwrap() = Some(loaded.clone());
                        snapshot = Some(loaded);
                    }
                }
            }
        }
        let Some(snapshot) = snapshot else {
            return Ok(false);
        };
        Ok(snapshot
            .bans
            .get(ip)
            .is_some_and(|until| Utc::now() < *until))
    }
}

async fn load_ip_bans(db: &PgPool) -> Result<IpBanSnapshot, Error> {
    let rows: Vec<IpBan> = sqlx::query_as(
        "SELECT ip, banned_until FROM ip_bans WHERE banned_until > clock_timestamp()",
    )
    .fetch_all(db)
    .await?;
    let bans = rows
        .into_iter()
        .map(|row| (row.ip, row.banned_until))
        .collect();
    Ok(IpBanSnapshot {
        loaded_at: Instant::now(),
        bans,
    })
}

#[cfg(test)]
mod tests;
