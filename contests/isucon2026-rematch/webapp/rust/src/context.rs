//! ハンドラーの共有状態。HTTPサーバーの起動・経路表から独立させる。
use sqlx::PgPool;

use crate::config::Config;
use crate::ip_ban_store::IpBanList;

pub struct HandlerContext {
    pub db: PgPool,
    pub config: Config,
    pub ip_bans: IpBanList,
    /// 有効な投稿期間の集合が変わるたびに増える版。SSEを早く起こす。
    pub window_version: tokio::sync::watch::Receiver<u64>,
}
