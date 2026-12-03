//! DB のプール：地域のプール・履歴のプール・書き込みの専用プール（SidePools）の作り方
use sqlx::PgPool;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

/// E349：接続の寿命と idle の上限。asia2 の PG backend（約 138 本）は使うほど私有メモリ（カタログ・計画のキャッシュ）が
/// 積み上がり、3〜4 走行ごとに swap が 500MB を超えて app を全台 restart していた。寿命（既定 300 秒）で接続を順に
/// 作り直し backend を入れ替える（1 本あたり約 5ms の再接続、約 0.4 本/秒）。idle（既定 60 秒）は走行の合間に接続を減らす。
/// `ISUREAL_DB_MAX_LIFETIME_SECS` / `ISUREAL_DB_IDLE_SECS`、0 で無効
fn pool_duration(name: &str, default_secs: u64) -> Option<std::time::Duration> {
    let secs = std::env::var(name)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .unwrap_or(default_secs);
    (secs > 0).then(|| std::time::Duration::from_secs(secs))
}

/// 書き込みの専用プール（image_write・post）。`env` の本数が正なら、渡されたプールと同じ接続設定で遅延接続のプールを
/// 最初の呼び出しで作る（E502：取得のたびの ping を省く）。
/// E508（E504 の最終日：欧米の投稿が asia の 1,300 件の後ろに並び、:52〜:53 に平均 6〜7 秒で終わって GP の判定に遅れた）：
/// asia 以外の待受は `{env}_EDGE` の本数の別のプールを使う（未設定・0 なら従来どおり同じプール）
pub(crate) struct SidePools {
    env: &'static str,
    name: &'static str,
    main: std::sync::OnceLock<Option<PgPool>>,
    edge: std::sync::OnceLock<Option<PgPool>>,
}

impl SidePools {
    pub(crate) const fn new(env: &'static str, name: &'static str) -> Self {
        Self {
            env,
            name,
            main: std::sync::OnceLock::new(),
            edge: std::sync::OnceLock::new(),
        }
    }

    /// asia の側の専用プール（作られていれば）
    pub(crate) fn main(&self) -> Option<&PgPool> {
        self.main.get()?.as_ref()
    }

    /// `region` の待受が使うプール。専用プールが無ければ `db`
    pub(crate) fn pick<'a>(&'static self, db: &'a PgPool, region: &str) -> &'a PgPool {
        if region != "asia"
            && let Some(edge) = self
                .edge
                .get_or_init(|| {
                    side_pool(
                        db,
                        &format!("{}_EDGE", self.env),
                        &format!("{}-edge", self.name),
                    )
                })
                .as_ref()
        {
            return edge;
        }
        self.main
            .get_or_init(|| side_pool(db, self.env, self.name))
            .as_ref()
            .unwrap_or(db)
    }

    /// E537（E534 の最終日：欧米の投稿のプール 4 本が空き 0、post_tx_begin 最大 2.5 秒で米国の投稿が 8 秒かかり GP 87）：
    /// 欧米の待受の別のプールが上限まで開いて空きが無く、asia の側のプールの空きが `lend_min` より多いときだけ、
    /// asia の側を使う（処理中の接続は取り上げない。asia の側にはこの本数が常に残る）。asia の待受は従来どおり
    pub(crate) fn pick_lending<'a>(
        &'static self,
        db: &'a PgPool,
        region: &str,
        lend_min: usize,
    ) -> &'a PgPool {
        let picked = self.pick(db, region);
        if region == "asia" || lend_min == 0 {
            return picked;
        }
        let Some(main) = self.main() else {
            return picked;
        };
        let exhausted =
            picked.num_idle() == 0 && picked.size() >= picked.options().get_max_connections();
        if exhausted && !std::ptr::eq(picked, main) && main.num_idle() > lend_min {
            crate::phase::POOL_LEND.record(std::time::Duration::ZERO);
            return main;
        }
        picked
    }
}

fn side_pool(db: &PgPool, env: &str, name: &str) -> Option<PgPool> {
    let conns: u32 = std::env::var(env)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(0);
    (conns > 0).then(|| {
        let pool = PgPoolOptions::new()
            .test_before_acquire(false)
            .max_connections(conns)
            .connect_lazy_with((*db.connect_options()).clone());
        crate::phase::register_pool(name.to_owned(), &pool);
        pool
    })
}

pub(super) async fn connect_pool(options: PgConnectOptions, max_connections: u32) -> PgPool {
    match PgPoolOptions::new()
        .test_before_acquire(false)
        .max_connections(max_connections)
        .max_lifetime(pool_duration("ISUREAL_DB_MAX_LIFETIME_SECS", 300))
        .idle_timeout(pool_duration("ISUREAL_DB_IDLE_SECS", 60))
        .connect_with(options)
        .await
    {
        Ok(db) => db,
        Err(err) => panic!("failed to ping database: {err}"),
    }
}

/// 欧米の履歴の複製（ISUREAL_HISTORY_DB_HOST があるときだけ）：初期データを読む別のプールを開く
pub(super) async fn open_history_pool(options: &PgConnectOptions) {
    let Some(host) = std::env::var("ISUREAL_HISTORY_DB_HOST")
        .ok()
        .filter(|host| !host.is_empty())
    else {
        return;
    };
    let conns: u32 = std::env::var("ISUREAL_HISTORY_DB_CONNS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(8);
    let history = connect_pool(options.clone().host(&host), conns).await;
    crate::phase::register_pool("history".to_owned(), &history);
    crate::db::set_history_db(history);
}

/// 状態の持ち主（ccarch-N6）：3地域を1プロセスで持ち ISUREAL_STATE_OWNER=1 のときだけ
/// 持ち主の読み込み・書き込みの後の読み直しは専用のプールで行う（ISUREAL_STATE_DB_CONNS、既定12、0 なら asia のプールを共有）。
/// 共有すると、人数が増えた E56 で asia のプールが詰まり、全地域の友達申請・承認などの読み直しが待たされた。
pub(super) async fn enable_state_owner(options: &PgConnectOptions, db: &PgPool) {
    if !crate::config::state_owner_wanted() {
        return;
    }
    let state_conns: u32 = std::env::var("ISUREAL_STATE_DB_CONNS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(12);
    let state_db = if state_conns > 0 && crate::state::replication::raw_owner().is_none() {
        let state_db = connect_pool(options.clone(), state_conns).await;
        crate::phase::register_pool("state".to_owned(), &state_db);
        state_db
    } else {
        db.clone()
    };
    if let Err(err) = crate::state::enable(&state_db).await {
        panic!("failed to load state owner: {err}");
    }
}
