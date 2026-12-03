//! 段階時間の集計（architect の計測）。要求ごとのログは出さず、1秒ごとに件数・平均・最大を
//! 1行だけ info で出す（`phase post_total=12/840.1/2300.4 ...`、単位 ms）。記録は原子変数の加算だけで、
//! 応答・認可・ロック・DB の動作は変えない。出力は `ISUREAL_PHASE_LOG=0` で止める（記録は残る）。
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::time::{Duration, Instant};

pub struct Phase {
    name: &'static str,
    count: AtomicU64,
    total_us: AtomicU64,
    max_us: AtomicU64,
}

impl Phase {
    const fn new(name: &'static str) -> Self {
        Self {
            name,
            count: AtomicU64::new(0),
            total_us: AtomicU64::new(0),
            max_us: AtomicU64::new(0),
        }
    }

    /// feature `measure` を外したビルドでは何もしない（原子変数の加算も時刻の読み取りもしない）
    #[inline]
    pub fn record(&self, elapsed: Duration) {
        if !cfg!(feature = "measure") {
            return;
        }
        let us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        self.count.fetch_add(1, Relaxed);
        self.total_us.fetch_add(us, Relaxed);
        self.max_us.fetch_max(us, Relaxed);
    }

    #[inline]
    pub fn since(&self, start: Instant) {
        if cfg!(feature = "measure") {
            self.record(start.elapsed());
        }
    }

    /// 早期 return を含む handler 全体を、drop の時点で記録する（measure を外すと時刻を読まない）
    #[inline]
    pub fn timer(&'static self) -> Timer {
        Timer(self, cfg!(feature = "measure").then(Instant::now))
    }

    fn take(&self) -> (u64, u64, u64) {
        (
            self.count.swap(0, Relaxed),
            self.total_us.swap(0, Relaxed),
            self.max_us.swap(0, Relaxed),
        )
    }
}

pub struct Timer(&'static Phase, Option<Instant>);

impl Drop for Timer {
    fn drop(&mut self) {
        if let Some(start) = self.1 {
            self.0.since(start);
        }
    }
}

/// 投稿：JPEG 検証（待ちを含む）、画像本体の INSERT、投稿のトランザクション、handler 全体
pub static POST_JPEG: Phase = Phase::new("post_jpeg");
pub static POST_BLOB: Phase = Phase::new("post_blob");
pub static POST_TX: Phase = Phase::new("post_tx");
pub static POST_TOTAL: Phase = Phase::new("post_total");
/// E538：欧米の待受の投稿の全体（asia の山と分けて見る）
pub static POST_TOTAL_EDGE: Phase = Phase::new("post_total_edge");
/// 欧米の投稿：handler の後に持ち主が待つ地域の複製 ACK（ACK=auth）
pub static POST_REPLICA_ACK_EDGE: Phase = Phase::new("post_replica_ack_edge");
/// EA：受け口が手元の複製で待つので、持ち主が地域の ACK 待ちを省いた投稿
pub static POST_REPLICA_ACK_EDGE_SKIP: Phase = Phase::new("post_replica_ack_edge_skip");
/// EA：受け口が 201 の位置まで手元の複製を待った時間（timeout は上限で成功を返した件数）
pub static EDGE_POST_LOCAL_ACK: Phase = Phase::new("edge_post_local_ack");
pub static EDGE_POST_LOCAL_ACK_TIMEOUT: Phase = Phase::new("edge_post_local_ack_timeout");
pub static POST_GATE: Phase = Phase::new("post_gate");
pub static HISTORY_GATE: Phase = Phase::new("history_gate");
/// GP priority：開始直後の asia の巡回の待ち（admission::gp_hold）
/// E855：最終日の asia の投稿の本文の枠の待ち（admission::asia_final_upload_slot）
pub static FINAL_UPLOAD_SLOT: Phase = Phase::new("final_upload_slot");
/// JPEG：手元の枠の待ち（遠隔が埋まって手元に戻った分）、手元の検証、遠隔の往復（成功分）
pub static JPEG_LOCAL_WAIT: Phase = Phase::new("jpeg_local_wait");
pub static JPEG_LOCAL: Phase = Phase::new("jpeg_local");
pub static JPEG_REMOTE: Phase = Phase::new("jpeg_remote");
/// E362：遠隔の失敗（接続の時間切れ＝送り先を 1 秒 down に、交換の失敗＝3 秒超えなど）。所要は失敗までの時間
pub static JPEG_REMOTE_CONNECT_FAIL: Phase = Phase::new("jpeg_remote_connect_fail");
pub static JPEG_REMOTE_EXCHANGE_FAIL: Phase = Phase::new("jpeg_remote_exchange_fail");
/// 画像 GET：メモリで決まらず SQL で可否を引いた分、handler 全体
pub static IMAGE_AUTH_SQL: Phase = Phase::new("image_auth_sql");
pub static IMAGE_TOTAL: Phase = Phase::new("image_total");
/// 直近の本体のメモリ（image_cache::recent）の当たり・外れの回数（所要は 0 で、count だけを見る）
pub static IMAGE_RECENT_HIT: Phase = Phase::new("image_recent_hit");
pub static IMAGE_RECENT_MISS: Phase = Phase::new("image_recent_miss");
/// 投稿のトランザクションの内訳（owner 経路）：BEGIN（プールの接続待ちを含む）と COMMIT（WAL の書き出し待ちを含む）
pub static POST_TX_BEGIN: Phase = Phase::new("post_tx_begin");
pub static POST_TX_COMMIT: Phase = Phase::new("post_tx_commit");
/// 友達申請の作成・ログインの handler 全体（書き込みの待ちが同じ PG に出るか）
pub static FRIEND_REQUEST_TOTAL: Phase = Phase::new("friend_request_total");
pub static LOGIN_TOTAL: Phase = Phase::new("login_total");
/// M1 B の判断用：owner login の直列化待ち・永続化待ち・複製の適用待ちを分ける。
pub static LOGIN_STATE_LOCK: Phase = Phase::new("login_state_lock");
pub static LOGIN_LOG_APPEND: Phase = Phase::new("login_log_append");
pub static LOGIN_LOG_SYNC: Phase = Phase::new("login_log_sync");
pub static LOGIN_REPLICA_ACK: Phase = Phase::new("login_replica_ack");
/// 15b の修正（main）：持ち主が未知の token を地域の複製に問い合わせて取り込んだ件数（所要は 0）
pub static SESSION_LOOKUP_IMPORT: Phase = Phase::new("session_lookup_import");
/// E802 の 401：未着 token の問い合わせの枠待ち（取れた件の待ち時間）と、上限までに枠・応答が得られず諦めた件
pub static SESSION_LOOKUP_PERMIT: Phase = Phase::new("session_lookup_permit");
pub static SESSION_LOOKUP_BUSY: Phase = Phase::new("session_lookup_busy");
/// E110（main 依頼1）：post_blob の内訳（E105 の順）。blob サービスへの PUT（まとめ同期待ちを含む）、書込プールの接続取得（BEGIN）、
/// 共有ロック＋HEAD、参照の INSERT＋COMMIT。post_blob は合計のまま残す
pub static POST_BLOB_PUT: Phase = Phase::new("post_blob_put");
pub static POST_BLOB_ACQUIRE: Phase = Phase::new("post_blob_acquire");
pub static POST_BLOB_HEAD: Phase = Phase::new("post_blob_head");
pub static POST_BLOB_GC_PROOF: Phase = Phase::new("post_blob_gc_proof");
pub static POST_BLOB_GC_FALLBACK: Phase = Phase::new("post_blob_gc_fallback");
pub static POST_BLOB_HEAD_PRIMARY: Phase = Phase::new("post_blob_head_primary");
pub static POST_BLOB_HEAD_EDGE: Phase = Phase::new("post_blob_head_edge");
pub static POST_BLOB_INSERT_COMMIT: Phase = Phase::new("post_blob_insert_commit");
/// JPEG：fast::validate が判定できず jpeg_decoder の検証へ戻った件数と所要（延長戦 5）
pub static JPEG_FALLBACK: Phase = Phase::new("jpeg_fallback");
/// 欧米の受け口で検証済みの印を受け、手元の検証を省いた件数（延長戦 4）
pub static JPEG_EDGE_TRUSTED: Phase = Phase::new("jpeg_edge_trusted");
/// 受け口（europe1・america1）：投稿 1 件の全体（検証＋asia1 への中継）と、そのうちの検証
pub static EDGE_POST: Phase = Phase::new("edge_post");
pub static EDGE_POST_JPEG: Phase = Phase::new("edge_post_jpeg");
/// 受け口：投稿の画像の署名を計算して asia1 へ渡した件数と所要。asia1：その署名を受けてキャッシュへ入れた件数（E869）
pub static EDGE_POST_SIGN: Phase = Phase::new("edge_post_sign");
pub static SIGN_EDGE_PRIMED: Phase = Phase::new("sign_edge_primed");
/// E579：受け口から asia1 への転送の枠の待ち
pub static EDGE_POST_FORWARD_WAIT: Phase = Phase::new("edge_post_forward_wait");
/// EB：受け口の本体の同期書き込み・asia2 への後送・asia1 が受け口から本体を取った回数
pub static EDGE_BODY_STORE: Phase = Phase::new("edge_body_store");
pub static EDGE_BODY_SHIP: Phase = Phase::new("edge_body_ship");
pub static EDGE_BODY_FALLBACK: Phase = Phase::new("edge_body_fallback");
/// 署名を欧米へ頼んだ件数と往復（延長戦 6）。失敗は送り先へ届かない・交換の失敗
pub static SIGN_REMOTE: Phase = Phase::new("sign_remote");
pub static SIGN_REMOTE_FAIL: Phase = Phase::new("sign_remote_fail");
/// A2'：画像 GET の検査の署名を asia2 へ頼んだ件数と往復・失敗（手元で計算した）
pub static SIGN_VERIFY_REMOTE: Phase = Phase::new("sign_verify_remote");
pub static SIGN_VERIFY_REMOTE_FAIL: Phase = Phase::new("sign_verify_remote_fail");
/// A2'：検証サービス（asia2）が同時数の上限で署名だけの要求を断った件数
pub static SIGN_SERVE_BUSY: Phase = Phase::new("sign_serve_busy");
pub static SIGN_BATCH_SINGLE: Phase = Phase::new("sign_batch_single");
pub static SIGN_BATCH_MULTI: Phase = Phase::new("sign_batch_multi");
pub static SIGN_BATCH_ITEM: Phase = Phase::new("sign_batch_item");
pub static SIGN_BATCH_WAIT: Phase = Phase::new("sign_batch_wait");
pub static SIGN_BATCH_FALLBACK: Phase = Phase::new("sign_batch_fallback");
/// main の依頼：画像 GET の署名の検査で事前計算にもキャッシュにも無かった件数を理由で分ける（欧米へ頼んだ署名の到着前・
/// このプロセスが出したがキャッシュから捨てた・別の exp で出した・出していない新しい画像・初期の画像で今の刻みでない exp・今の刻み）
pub static SIGN_VERIFY_MISS_PENDING: Phase = Phase::new("sign_verify_miss_pending");
pub static SIGN_VERIFY_MISS_EVICTED: Phase = Phase::new("sign_verify_miss_evicted");
pub static SIGN_VERIFY_MISS_OTHER_EXP: Phase = Phase::new("sign_verify_miss_other_exp");
pub static SIGN_VERIFY_MISS_FOREIGN_NEW: Phase = Phase::new("sign_verify_miss_foreign_new");
pub static SIGN_VERIFY_MISS_INITIAL_STALE_EXP: Phase =
    Phase::new("sign_verify_miss_initial_stale_exp");
pub static SIGN_VERIFY_MISS_INITIAL_CURRENT_EXP: Phase =
    Phase::new("sign_verify_miss_initial_current_exp");
/// 手元で HMAC×1000 を計算した件数（作る側・画像 GET の検証側）と、署名キャッシュの分割を捨てた回数（延長戦 7）
pub static SIGN_LOCAL: Phase = Phase::new("sign_local");
/// 案 8：asia1 が asia2 のアプリへ送った署名の件数・送れず捨てた件数、asia2 のアプリが受け入れた件数
pub static SIGN_PRIME_SENT: Phase = Phase::new("sign_prime_sent");
pub static SIGN_PRIME_DROPPED: Phase = Phase::new("sign_prime_dropped");
pub static SIGN_PRIME_RECEIVED: Phase = Phase::new("sign_prime_received");
pub static SIGN_LOCAL_VERIFY: Phase = Phase::new("sign_local_verify");
pub static SIGN_CACHE_CLEAR: Phase = Phase::new("sign_cache_clear");
/// pack の mmap（延長戦 8）：本体のページが全部メモリにあってそのまま返した件数／ページに触れて読み込んだ件数と所要
pub static IMAGE_PACK_RESIDENT: Phase = Phase::new("image_pack_resident");
pub static IMAGE_PACK_FAULT: Phase = Phase::new("image_pack_fault");
/// E675（最終盤の 10 秒で blocking のスレッドが 107→165 本、anon +812MB）：pack の pread の枠を待った件数と所要
pub static IMAGE_PACK_READ_WAIT: Phase = Phase::new("image_pack_read_wait");
pub static IMAGE_PACK_REMOTE: Phase = Phase::new("image_pack_remote");
pub static IMAGE_PACK_REMOTE_MANY: Phase = Phase::new("image_pack_remote_many");
pub static IMAGE_PACK_REMOTE_FALLBACK: Phase = Phase::new("image_pack_remote_fallback");
/// E677（最終盤に isureal-bulk の blocking が 77 本）：派生キャッシュの本体を tokio::fs で読んだ件数と所要／blob にだけ置いた ID なので読まずに省いた件数
pub static IMAGE_CACHE_FS_READ: Phase = Phase::new("image_cache_fs_read");
pub static IMAGE_CACHE_FS_SKIP: Phase = Phase::new("image_cache_fs_skip");
/// 延長戦 15a：欧米の履歴の複製が手元で返した画像の件数と、持ち主へ中継した件数
pub static REPLICA_IMAGE_LOCAL: Phase = Phase::new("replica_image_local");
pub static REPLICA_IMAGE_RELAY: Phase = Phase::new("replica_image_relay");
/// N2：複製が走行中の新しい画像を手元の写しから返した件数と、持ち主の 200 の本体を写しに覚えた件数
pub static REPLICA_IMAGE_RECENT: Phase = Phase::new("replica_image_recent");
pub static REPLICA_IMAGE_REMEMBER: Phase = Phase::new("replica_image_remember");
/// P2：asia1 が history pack で返した Memories の件数と、走行中に読み直された投稿に当たって SQL 版へ戻した件数
pub static MEMORIES_PACK: Phase = Phase::new("memories_pack");
pub static MEMORIES_PACK_FALLBACK: Phase = Phase::new("memories_pack_fallback");
/// L02a：asia1 が history pack で export の対象を作った件数と、走行中に読み直された投稿に当たって SQL 版へ戻した件数
pub static EXPORT_PACK: Phase = Phase::new("export_pack");
pub static EXPORT_PACK_FALLBACK: Phase = Phase::new("export_pack_fallback");
/// ADV-D2：一般の書き込みが投稿の専用プールを借りた件数
pub static POOL_LEND: Phase = Phase::new("pool_lend");
/// 延長戦 15：履歴（Memories・export）を地域内で返した件数と、中継した理由（複製の切断・未着の token・利用者の条件）
pub static REPLICA_HISTORY_LOCAL: Phase = Phase::new("replica_history_local");
pub static REPLICA_HISTORY_RELAY_LINK: Phase = Phase::new("replica_history_relay_link");
pub static REPLICA_HISTORY_RELAY_SESSION: Phase = Phase::new("replica_history_relay_session");
/// E734/E735：欧米の受け口の投稿の 201 の位置を、複製の read-your-writes に覚えた回数
pub static REPLICA_EDGE_REMEMBER: Phase = Phase::new("replica_edge_remember");
/// E734/E735：投稿の地域の待ちを、処理の前に決められず処理の後に決めた回数（late）・それでも決まらず全複製を待った回数（all）
pub static REPLICA_POST_WAIT_LATE: Phase = Phase::new("replica_post_wait_late");
pub static REPLICA_POST_WAIT_ALL: Phase = Phase::new("replica_post_wait_all");
/// E734/E735：投稿の複製の待ちが上限で切れた（201 のまま返した）回数
pub static REPLICA_POST_WAIT_TIMEOUT: Phase = Phase::new("replica_post_wait_timeout");
pub static REPLICA_HISTORY_RELAY_USER: Phase = Phase::new("replica_history_relay_user");
pub static REPLICA_RELAY_OTHER: Phase = Phase::new("replica_relay_other");
pub static REPLICA_HISTORY_RELAY_STALE: Phase = Phase::new("replica_history_relay_stale");
pub static REPLICA_HISTORY_RELAY_RUN: Phase = Phase::new("replica_history_relay_run");
/// 延長戦 15b：手元で受けたログイン・ログアウトを持ち主へ届けた件数と往復、失敗
pub static REPLICA_SESSION_IMPORT: Phase = Phase::new("replica_session_import");
pub static REPLICA_SESSION_IMPORT_FAIL: Phase = Phase::new("replica_session_import_fail");
pub static REPLICA_LOGIN_LOCAL: Phase = Phase::new("replica_login_local");
pub static REPLICA_LOGIN_RELAY: Phase = Phase::new("replica_login_relay");
pub static REPLICA_ACK_FAIL: Phase = Phase::new("replica_ack_fail");
/// main 依頼（follow の止まり）：複製の切断の回数・大きい batch（写真）の解析の所要・見張りが follow を起こし直した回数
pub static REPLICA_DISCONNECT: Phase = Phase::new("replica_disconnect");
pub static REPLICA_LARGE_BATCH: Phase = Phase::new("replica_large_batch");
pub static REPLICA_FOLLOW_RESTART: Phase = Phase::new("replica_follow_restart");
/// friends-of-friends の点数の照合で、メモリと DB が食い違ったうち、計算し直すと一致した（時刻差）件数と、なお違った（取りこぼし）件数
pub static FOF_AUDIT_TIMING: Phase = Phase::new("fof_audit_timing");
pub static FOF_AUDIT_PERSISTENT: Phase = Phase::new("fof_audit_persistent");
/// G1：asia1 の前段が asia の読み取りを asia2 の状態の写しへ送った件数
pub static FRONT_RELAY_REPLICA: Phase = Phase::new("front_relay_replica");
/// N1（時刻の規則）：複製が読み取り系を手元で返した件数・鮮度不足で中継した件数・鮮度を待った時間、持ち主が書き込みの応答を遅らせた時間
pub static REPLICA_READ_LOCAL: Phase = Phase::new("replica_read_local");
pub static REPLICA_READ_RELAY_STALE: Phase = Phase::new("replica_read_relay_stale");
pub static REPLICA_FRESH_WAIT: Phase = Phase::new("replica_fresh_wait");
/// B の印の待ちの内訳：持ち主の stream の組み立て（印の時刻を付けてから frame を出すまで）・次の frame を求められるまでの
/// 間隔（送信の詰まり）、複製の印の遅れ（受けた時刻−印の時刻、片道を含む）・当て終わるまで（progress の lock 待ちを含む）
pub static REPLICA_STREAM_BUILD: Phase = Phase::new("replica_stream_build");
pub static REPLICA_STREAM_PULL_GAP: Phase = Phase::new("replica_stream_pull_gap");
pub static REPLICA_MARK_LAG: Phase = Phase::new("replica_mark_lag");
pub static REPLICA_MARK_APPLY: Phase = Phase::new("replica_mark_apply");
/// N1′：持ち主の asia の書き込みの応答の保留（保留した時間・ACK の待ちが H を超えて保留しなかった数）と、
/// 受け口の印の遅れが D＋3ms・D＋1ms を割った数（後者で 10 秒は B に戻す）
pub static N1_WRITE_HOLD: Phase = Phase::new("n1_write_hold");
pub static N1_WRITE_HOLD_SKIP: Phase = Phase::new("n1_write_hold_skip");
pub static N1_LAG_WARN: Phase = Phase::new("n1_lag_warn");
pub static N1_LAG_TRIP: Phase = Phase::new("n1_lag_trip");
/// 全複製・地域の複製の反映待ち（持ち主の ACK=auth の書き込み、PATCH /api/me・プロフィール画像・取り消し）と、
/// 複製が送る受け取り確認の往復（送ってから持ち主の 204 を受けるまで）
pub static REPLICA_AUTH_WAIT_ALL: Phase = Phase::new("replica_auth_wait_all");
pub static REPLICA_AUTH_WAIT_REGION: Phase = Phase::new("replica_auth_wait_region");
pub static REPLICA_ACK_RTT: Phase = Phase::new("replica_ack_rtt");
/// M0（B の再挑戦の条件）：状態（OwnerState の Inner、std の RwLock）と複製の進み（ReplicaProgress、tokio の RwLock）の
/// ロックを「待たされた」時間（すぐ取れたときは記録しない）と、フィードの採点が状態の読みロックを持つ時間
pub static STATE_READ_WAIT: Phase = Phase::new("state_read_wait");
pub static STATE_WRITE_WAIT: Phase = Phase::new("state_write_wait");
pub static REPLICA_PROGRESS_READ_WAIT: Phase = Phase::new("replica_progress_read_wait");
pub static REPLICA_PROGRESS_WRITE_WAIT: Phase = Phase::new("replica_progress_write_wait");
pub static STATE_FEED_RANK: Phase = Phase::new("state_feed_rank");

pub static REGIONAL_SESSION_CHECK: Phase = Phase::new("regional_session_check");
pub static REGIONAL_SESSION_CHANGE: Phase = Phase::new("regional_session_change");
/// Actual group fdatasync calls, including failures; not the number of log rows.
pub static SESSION_LOG_SYNC_IO: Phase = Phase::new("session_log_sync_io");

static ALL: [&Phase; 133] = [
    &REPLICA_STREAM_BUILD,
    &REPLICA_STREAM_PULL_GAP,
    &REPLICA_MARK_LAG,
    &REPLICA_MARK_APPLY,
    &N1_WRITE_HOLD,
    &N1_WRITE_HOLD_SKIP,
    &N1_LAG_WARN,
    &N1_LAG_TRIP,
    &REPLICA_AUTH_WAIT_ALL,
    &REPLICA_AUTH_WAIT_REGION,
    &REPLICA_ACK_RTT,
    &STATE_READ_WAIT,
    &STATE_WRITE_WAIT,
    &REPLICA_PROGRESS_READ_WAIT,
    &REPLICA_PROGRESS_WRITE_WAIT,
    &STATE_FEED_RANK,
    &REGIONAL_SESSION_CHECK,
    &REGIONAL_SESSION_CHANGE,
    &SESSION_LOG_SYNC_IO,
    &MEMORIES_PACK,
    &MEMORIES_PACK_FALLBACK,
    &EXPORT_PACK,
    &EXPORT_PACK_FALLBACK,
    &POOL_LEND,
    &REPLICA_READ_LOCAL,
    &REPLICA_READ_RELAY_STALE,
    &REPLICA_FRESH_WAIT,
    &SESSION_LOOKUP_IMPORT,
    &SESSION_LOOKUP_PERMIT,
    &SESSION_LOOKUP_BUSY,
    &REPLICA_ACK_FAIL,
    &REPLICA_DISCONNECT,
    &REPLICA_LARGE_BATCH,
    &REPLICA_FOLLOW_RESTART,
    &FOF_AUDIT_TIMING,
    &FOF_AUDIT_PERSISTENT,
    &FRONT_RELAY_REPLICA,
    &REPLICA_LOGIN_LOCAL,
    &REPLICA_LOGIN_RELAY,
    &REPLICA_SESSION_IMPORT,
    &REPLICA_SESSION_IMPORT_FAIL,
    &REPLICA_HISTORY_RELAY_RUN,
    &REPLICA_HISTORY_RELAY_STALE,
    &REPLICA_HISTORY_LOCAL,
    &REPLICA_HISTORY_RELAY_LINK,
    &REPLICA_HISTORY_RELAY_SESSION,
    &REPLICA_EDGE_REMEMBER,
    &REPLICA_POST_WAIT_LATE,
    &REPLICA_POST_WAIT_ALL,
    &REPLICA_POST_WAIT_TIMEOUT,
    &REPLICA_HISTORY_RELAY_USER,
    &REPLICA_RELAY_OTHER,
    &REPLICA_IMAGE_LOCAL,
    &REPLICA_IMAGE_RELAY,
    &REPLICA_IMAGE_RECENT,
    &REPLICA_IMAGE_REMEMBER,
    &IMAGE_PACK_RESIDENT,
    &IMAGE_PACK_FAULT,
    &IMAGE_PACK_READ_WAIT,
    &IMAGE_PACK_REMOTE,
    &IMAGE_PACK_REMOTE_MANY,
    &IMAGE_PACK_REMOTE_FALLBACK,
    &IMAGE_CACHE_FS_READ,
    &IMAGE_CACHE_FS_SKIP,
    &SIGN_LOCAL,
    &SIGN_PRIME_SENT,
    &SIGN_PRIME_DROPPED,
    &SIGN_PRIME_RECEIVED,
    &SIGN_LOCAL_VERIFY,
    &SIGN_CACHE_CLEAR,
    &SIGN_REMOTE,
    &SIGN_REMOTE_FAIL,
    &SIGN_VERIFY_REMOTE,
    &SIGN_VERIFY_REMOTE_FAIL,
    &SIGN_SERVE_BUSY,
    &SIGN_BATCH_SINGLE,
    &SIGN_BATCH_MULTI,
    &SIGN_BATCH_ITEM,
    &SIGN_BATCH_WAIT,
    &SIGN_BATCH_FALLBACK,
    &SIGN_VERIFY_MISS_PENDING,
    &SIGN_VERIFY_MISS_EVICTED,
    &SIGN_VERIFY_MISS_OTHER_EXP,
    &SIGN_VERIFY_MISS_FOREIGN_NEW,
    &SIGN_VERIFY_MISS_INITIAL_STALE_EXP,
    &SIGN_VERIFY_MISS_INITIAL_CURRENT_EXP,
    &JPEG_FALLBACK,
    &JPEG_EDGE_TRUSTED,
    &EDGE_POST,
    &EDGE_POST_JPEG,
    &EDGE_POST_SIGN,
    &SIGN_EDGE_PRIMED,
    &EDGE_POST_FORWARD_WAIT,
    &EDGE_BODY_STORE,
    &EDGE_BODY_SHIP,
    &EDGE_BODY_FALLBACK,
    &JPEG_REMOTE_CONNECT_FAIL,
    &JPEG_REMOTE_EXCHANGE_FAIL,
    &IMAGE_RECENT_HIT,
    &IMAGE_RECENT_MISS,
    &POST_BLOB_PUT,
    &POST_BLOB_ACQUIRE,
    &POST_BLOB_HEAD,
    &POST_BLOB_GC_PROOF,
    &POST_BLOB_GC_FALLBACK,
    &POST_BLOB_HEAD_PRIMARY,
    &POST_BLOB_HEAD_EDGE,
    &POST_BLOB_INSERT_COMMIT,
    &POST_TOTAL,
    &POST_TOTAL_EDGE,
    &POST_REPLICA_ACK_EDGE,
    &POST_REPLICA_ACK_EDGE_SKIP,
    &EDGE_POST_LOCAL_ACK,
    &EDGE_POST_LOCAL_ACK_TIMEOUT,
    &POST_GATE,
    &HISTORY_GATE,
    &FINAL_UPLOAD_SLOT,
    &POST_JPEG,
    &POST_BLOB,
    &POST_TX,
    &JPEG_LOCAL_WAIT,
    &JPEG_LOCAL,
    &JPEG_REMOTE,
    &IMAGE_TOTAL,
    &IMAGE_AUTH_SQL,
    &POST_TX_BEGIN,
    &POST_TX_COMMIT,
    &FRIEND_REQUEST_TOTAL,
    &LOGIN_TOTAL,
    &LOGIN_STATE_LOCK,
    &LOGIN_LOG_APPEND,
    &LOGIN_LOG_SYNC,
    &LOGIN_REPLICA_ACK,
];

// 接続プールの使用状況（名前, プール）。毎秒 `pool_<名前>=接続数/空き/上限` を同じ行に足す。空き0が続けば接続待ち
static POOLS: std::sync::Mutex<Vec<(String, sqlx::PgPool)>> = std::sync::Mutex::new(Vec::new());

/// 作ったプールを記録する（server.rs）。PgPool は参照の複製なので保持の費用は小さい
pub fn register_pool(name: String, pool: &sqlx::PgPool) {
    POOLS.lock().unwrap().push((name, pool.clone()));
}

/// 登録された全プール（名前, プール）。接続の温め（warmup.rs）が使う
pub fn registered_pools() -> Vec<(String, sqlx::PgPool)> {
    POOLS.lock().unwrap().clone()
}

fn pool_usage(out: &mut String) -> bool {
    let mut busy = false;
    for (name, pool) in POOLS.lock().unwrap().iter() {
        let (size, idle, max) = (pool.size(), pool.num_idle(), pool.options().get_max_connections());
        busy |= idle == 0 && size > 0;
        let _ = write!(out, " pool_{name}={size}/{idle}/{max}");
    }
    busy
}

fn line() -> Option<String> {
    let mut out = String::from("phase");
    let mut any = false;
    for phase in ALL {
        let (count, total, max) = phase.take();
        if count == 0 {
            continue;
        }
        any = true;
        let _ = write!(
            out,
            " {}={}/{:.1}/{:.1}",
            phase.name,
            count,
            total as f64 / count as f64 / 1000.0,
            max as f64 / 1000.0
        );
    }
    // 段階の記録が無い秒でも、空きの無いプールがあれば出す
    let busy = pool_usage(&mut out);
    (any || busy).then_some(out)
}

/// 1プロセスで1回だけ呼ぶ（main）。
pub fn spawn_reporter() {
    // measure を外したビルドでは出さない（記録も無い）
    if !cfg!(feature = "measure")
        || std::env::var("ISUREAL_PHASE_LOG").is_ok_and(|value| value == "0")
    {
        return;
    }
    tokio::spawn(async {
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            if let Some(line) = line() {
                crate::logger::info(&line);
            }
            // M0b：ISUREAL_LOCK_TRACE_US を設定したときだけ、状態のロックを長く持った呼び出し元
            if let Some(line) = crate::timed_lock::hold_line() {
                crate::logger::info(&line);
            }
        }
    });
}

#[cfg(all(test, feature = "measure"))]
mod tests;
