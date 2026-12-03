//! アプリの組み立て：プールを開き、背景のサービスを始め、経路の表に層を付ける。待受を開く
use std::io;
use std::net::SocketAddr;
use std::str::FromStr;
use std::sync::Arc;

use axum::Router;
use axum::serve::ListenerExt;
use sqlx::postgres::PgConnectOptions;

use crate::action_log::ActionLog;
use crate::config::Config;
use crate::ip_ban::IpBanList;
use crate::lane::{BulkLane, BulkSettings};

mod middleware;
mod pools;
mod routes;

pub use middleware::run_to_completion;
pub(crate) use pools::SidePools;
use middleware::with_middleware;
use pools::connect_pool;
use routes::routes;

// 既存の外部テスト・利用者のimportを保つ。handler本体はcontextへ直接依存する。
pub use crate::context::HandlerContext;

/// 背景のサービス（それぞれ env が無ければ何もしない）
fn start_services(config: &Config) {
    // P2：初期データの Memories の pack（ISUREAL_HISTORY_PACK、未設定なら何もしない）を別スレッドで読む
    crate::history_pack::start_loading();
    // 最終盤のメモリの圧迫（main の依頼）：ISUREAL_MEMORY_CENSUS_SECS の間隔で RSS の内訳と主な集まりの件数を記録する
    crate::census::start_from_env();
    crate::sign_precompute::start(
        config,
        crate::image_signature::compute_image_signature,
        crate::image_signature::image_exp_at,
        crate::image_signature::image_exp_step(),
    );
    // JPEG の検証サービス（research C5）。ISUREAL_JPEG_SERVE があるプロセスだけが1回開く
    crate::jpeg::serve_from_env();
    // 延長戦 4：欧米の受け口で投稿の JPEG を検証してから asia1 へ送る（ISUREAL_EDGE_POST_LISTEN があるプロセスだけ）
    crate::edge_post::serve_from_env();
}

pub async fn new_server(config: Config) -> Router {
    if !crate::user::valid_region(&config.region) {
        panic!("invalid server region: {}", config.region);
    }
    if std::env::var("ISUREAL_STATE_REPLICAS").is_ok_and(|s| !s.is_empty()) {
        assert!(
            crate::config::state_owner_wanted(),
            "ISUREAL_STATE_REPLICAS requires the state owner"
        );
    }

    let options = match PgConnectOptions::from_str(&config.database_dsn()) {
        Ok(options) => options.statement_cache_capacity(512),
        Err(err) => panic!("failed to open database: {err}"),
    };
    // 1台に複数地域のプロセスを置くため、上限を環境変数で調整できるようにする
    // 地域ごとの上限（ISUREAL_DB_MAX_CONNS_ASIA など）があればそれを使う。1プロセスで3地域を持つとき、asia の
    // 利用者の要求と状態の持ち主の読み直しが asia のプールに集まり、europe・america のプールは空いていた（E56）
    let max_connections = std::env::var(format!(
        "ISUREAL_DB_MAX_CONNS_{}",
        config.region.to_ascii_uppercase()
    ))
    .ok()
    .or_else(|| std::env::var("ISUREAL_DB_MAX_CONNS").ok())
    .and_then(|value| value.parse().ok())
    .unwrap_or(30);
    // 重い読み取りへ回す接続は合計の内数（ccarch-N2）
    let bulk = BulkSettings::from_env(max_connections);
    let db = connect_pool(options.clone(), max_connections - bulk.db_conns).await;
    crate::phase::register_pool(config.region.clone(), &db);
    pools::open_history_pool(&options).await;

    start_services(&config);
    let action_log = ActionLog::new(&config.log_level, io::stdout());
    pools::enable_state_owner(&options, &db).await;
    // I1：持ち主の差分の応答を専用ランタイムの待受でも受ける（ISUREAL_REPLICATION_LISTEN があるときだけ）
    if crate::config::state_owner_wanted() {
        crate::replica::serve_changes_from_env();
    }
    // 15b の修正（main）：複製は、持ち主からのセッションの問い合わせを専用の待受で受ける（ISUREAL_SESSION_LOOKUP_LISTEN があるときだけ）
    let replica = crate::replica::Replica::from_env(db.clone(), &config.region)
        .await
        .expect("invalid state replica configuration");
    assert!(std::env::var_os("ISUREAL_SESSION_AUTHORITY_LOG").is_none() || replica.is_some(),
        "regional session authority requires a state replica");
    crate::replica::session_lookup::serve_session_lookup_from_env();
    let window_version = match crate::state::replication::raw_owner() {
        Some(state) => state.subscribe_windows(),
        None => crate::notification_api::spawn_window_watcher(db.clone()),
    };
    let priority = crate::lane::region_priority(&config.region);
    let handler_context = Arc::new(HandlerContext {
        db,
        config: config.clone(),
        ip_bans: IpBanList::default(),
        window_version: window_version.clone(),
    });
    // 重い読み取りのプールは専用ランタイムの上で作る（接続の I/O 登録をそのランタイムに置く）
    let lane = if bulk.enabled() {
        let handle = crate::lane::build_runtime(bulk);
        let bulk_db = handle
            .spawn(connect_pool(options, bulk.db_conns))
            .await
            .expect("failed to connect bulk pool");
        crate::phase::register_pool(format!("bulk-{}", config.region), &bulk_db);
        let images = crate::lane::images_for_region(&config.region);
        let context = Arc::new(HandlerContext {
            db: bulk_db,
            config,
            ip_bans: IpBanList::default(),
            window_version,
        });
        Some(Arc::new(BulkLane {
            handle,
            router: routes(context),
            images,
        }))
    } else {
        None
    };

    with_middleware(
        routes(handler_context.clone()),
        handler_context,
        action_log,
        priority,
        replica,
        lane,
        std::env::var("ISUREAL_PRUNE_DISABLED_LAYERS").is_ok_and(|value| value == "1"),
    )
}

/// 待受の backlog。tokio の `TcpListener::bind` は 128 で、asia1 では接続の山で accept 待ちが溢れて SYN を取りこぼし
/// （TcpExtListenOverflows 6,341）、ベンチと asia1 の間の中継点が 503 を返していた（E306・E321・E327 の notifications）。
/// net.core.somaxconn（4096）を上限にカーネルが丸める
const LISTEN_BACKLOG: u32 = 4096;

pub async fn start(server: Router, address: &str) -> io::Result<()> {
    let socket_address: SocketAddr = address
        .parse()
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, format!("{address}: {err}")))?;
    let socket = if socket_address.is_ipv4() {
        tokio::net::TcpSocket::new_v4()?
    } else {
        tokio::net::TcpSocket::new_v6()?
    };
    socket.set_reuseaddr(true)?;
    // E583（marie673 の 63 万点の表の施策「TCP 受信窓 32KB」：投稿のアップロードが経路の列を伸ばすのを抑える。
    // こちらでも負荷時に europe1↔asia1 の往復が 100ms から 280〜510ms に伸びている＝rtt_europe1）：直受けの :80 だけ
    // 受信バッファを `ISUREAL_LISTEN_RCVBUF_BYTES`（既定 0＝カーネルの自動調整のまま）にする。受け入れた接続に引き継がれる。
    // 撤回は行を外して deploy unit
    if socket_address.port() == 80
        && let Some(bytes) = std::env::var("ISUREAL_LISTEN_RCVBUF_BYTES")
            .ok()
            .and_then(|value| value.parse::<u32>().ok())
            .filter(|bytes| *bytes > 0)
    {
        socket.set_recv_buffer_size(bytes)?;
    }
    socket.bind(socket_address)?;
    let listener = crate::census::tasks::TrackedListener::new(
        socket.listen(LISTEN_BACKLOG)?,
        socket_address.port(),
    )
    .tap_io(|tcp| {
        let _ = tcp.inner.set_nodelay(true);
    });
    // 待受の種類（直受けの :80 か、前段のある :8080〜:8082 か）を要求に付ける。request_drain（I4）が見る
    let kind = crate::request_drain::ListenerKind::of_listen_address(address);
    axum::serve(
        listener,
        server
            .layer(axum::Extension(kind))
            .into_make_service_with_connect_info::<SocketAddr>(),
    )
    .await
}

#[cfg(test)]
pub(crate) use middleware::tests::owner_middleware_for_test;

#[cfg(test)]
mod tests;
