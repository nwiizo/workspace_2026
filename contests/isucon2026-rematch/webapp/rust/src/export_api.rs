use std::sync::Arc;

use axum::Extension;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderValue, header};
use axum::response::Response;
use bytes::Bytes;
use serde::Serialize;

use crate::api_error::Error;
use crate::context::HandlerContext;
use crate::post::{POST_COLUMNS, Post};
use crate::post_api::{CreatePostResponse, PostResponseBuilder};
use crate::session::Session;

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportPostResponse {
    #[serde(flatten)]
    pub create_post_response: CreatePostResponse,
    pub image_path: String,
}

pub async fn export_posts_handler(
    State(h): State<Arc<HandlerContext>>,
    Extension(session): Extension<Session>,
) -> Result<Response, Error> {
    let user_id = &session.user_id;
    // 延長戦 15：欧米の履歴の複製で、走行中に投稿を変えた作者の export は全期間なので中継する
    if crate::db::history_db_opt().is_some()
        && crate::state::owner().is_some_and(|state| state.changed_in_run(user_id))
    {
        crate::phase::REPLICA_HISTORY_RELAY_RUN.record(std::time::Duration::ZERO);
        return Ok(crate::memory_api::history_relay_response());
    }
    let author = crate::state::sync::get_user_fast(&h.db, user_id).await?;
    // L02a：持ち主（asia1）は、走行中に投稿を変えていない作者の対象を初期データの pack で作る（asia2 の PG を読まない）
    let posts = match crate::history_pack::export_posts(user_id) {
        Some(posts) => posts,
        None => export_posts_from_db(&h.db, user_id).await?,
    };
    // 延長戦 15（H5）：欧米の履歴の複製で、走行中に読み直された投稿が含まれるなら持ち主へ中継し直す
    if crate::memory_api::history_relay_needed(posts.iter().map(|post| post.id.as_str())) {
        return Ok(crate::memory_api::history_relay_response());
    }

    // 同時に作るエクスポートを絞り、画像は EXPORT_CHUNK 件ずつ読んで zip に書いたら捨てる。
    // 全画像を一度に読み（DB 分はさらに複製）、zip 全体も持つと1回で画像合計の約2〜3倍のメモリになり、
    // 過去の投稿が数百件の利用者のエクスポートが重なって asia1 が OOM で落ちた（E52 #50615、RSS 2.7GB）。
    let (permit, spilled) = acquire_export_permit().await?;
    // ichyo の export.rs を設計参照。ZIP・署名の同期処理で通常のリクエストを扱うワーカーを占有しない。
    // 画像は従来どおり小分けに取得する。切断されても実行中の作成が終わるまで枠を保持する。
    let runtime = tokio::runtime::Handle::current();
    // E745 の fp perf：先に確保した zip の Vec への画像の複製で、新しいページの fault とゼロ埋めが export の
    // 約半分（asia1 の busy の約5%）。zip は Stored なので見出しだけを作り、画像は読んだ Bytes をそのまま並べて送る。
    let (parts, len) = tokio::task::spawn_blocking(move || -> Result<(Vec<Bytes>, u64), Error> {
        let _permit = permit;
        let mut zip = StoredZip::with_entries(posts.len() + 1);
        let mut items = Vec::with_capacity(posts.len());
        let post_responses = PostResponseBuilder::new(&author, posts.len());
        for chunk in posts.chunks(EXPORT_CHUNK) {
            let images =
                runtime.block_on(load_images(crate::db::history_db(&h.db), chunk, spilled))?;
            for (post, image_data) in chunk.iter().zip(images) {
                let image_path = format!("images/{:06}.jpg", items.len() + 1);
                let crc = image_crc(&post.image_id, &image_data);
                zip.add_with_crc(&image_path, image_data, crc)?;
                items.push(ExportPostResponse {
                    create_post_response: post_responses.build(post),
                    image_path,
                });
            }
        }
        // E725 の perf で deflate が asia1 の CPU の 1.1%。帯域は律速から外れたので圧縮しない
        let mut manifest = serde_json::to_vec(&items)?;
        manifest.push(b'\n');
        zip.add("posts.json", Bytes::from(manifest))?;
        zip.finish()
    })
    .await
    .map_err(anyhow::Error::from)??;
    let mut response = Response::new(Body::from_stream(futures_util::stream::iter(
        parts.into_iter().map(Ok::<_, std::convert::Infallible>),
    )));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/zip"),
    );
    response
        .headers_mut()
        .insert(header::CONTENT_LENGTH, HeaderValue::from(len));
    response.headers_mut().insert(
        header::CONTENT_DISPOSITION,
        HeaderValue::from_static(r#"attachment; filename="isureal-posts.zip""#),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    Ok(response)
}

/// 無圧縮（Stored）の zip を、見出しと本体の Bytes の列として組み立てる（本体は複製しない）。
/// 見出しは従来の zip crate の Stored と同じ項目（1980-01-01、unix の 0644、拡張なし）。ZIP64 は使わない。
struct StoredZip {
    parts: Vec<Bytes>,
    central: Vec<u8>,
    offset: u64,
    entries: u16,
}

const CRC_SHARDS: usize = 16;
const CRC_SHARD_LIMIT: usize = 2048;

fn crc_cache_enabled() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var("ISUREAL_EXPORT_CRC_CACHE").is_ok_and(|v| v == "1"))
}

/// 画像 ID ごとの CRC32（初期画像は不変）。長さが違えば再計算する。分割したマップで上限つき
fn image_crc(image_id: &str, data: &[u8]) -> u32 {
    type Shard = std::sync::Mutex<crate::fast_map::FastMap<String, (usize, u32)>>;
    static SHARDS: std::sync::OnceLock<Vec<Shard>> = std::sync::OnceLock::new();
    if !crc_cache_enabled() {
        return crc32fast::hash(data);
    }
    let shards = SHARDS.get_or_init(|| (0..CRC_SHARDS).map(|_| Shard::default()).collect());
    let slot = image_id.bytes().fold(0usize, |h, b| h.wrapping_mul(31).wrapping_add(b as usize))
        % CRC_SHARDS;
    if let Some(&(len, crc)) = shards[slot].lock().unwrap().get(image_id)
        && len == data.len()
    {
        return crc;
    }
    let crc = crc32fast::hash(data);
    let mut map = shards[slot].lock().unwrap();
    if map.len() < CRC_SHARD_LIMIT {
        map.insert(image_id.to_owned(), (data.len(), crc));
    }
    crc
}

const DOS_DATE_1980_01_01: u16 = (1 << 5) | 1;

impl StoredZip {
    fn with_entries(entries: usize) -> Self {
        Self {
            parts: Vec::with_capacity(entries * 2 + 1),
            central: Vec::with_capacity(entries * 64 + 22),
            offset: 0,
            entries: 0,
        }
    }

    fn add(&mut self, name: &str, data: Bytes) -> Result<(), Error> {
        let crc = crc32fast::hash(&data);
        self.add_with_crc(name, data, crc)
    }

    fn add_with_crc(&mut self, name: &str, data: Bytes, crc: u32) -> Result<(), Error> {
        let too_large = || anyhow::anyhow!("export zip exceeds the non-ZIP64 limits");
        let size = u32::try_from(data.len()).map_err(|_| too_large())?;
        let name_len = u16::try_from(name.len()).map_err(|_| too_large())?;
        let header_offset = u32::try_from(self.offset).map_err(|_| too_large())?;
        self.entries = self
            .entries
            .checked_add(1)
            .filter(|n| *n < u16::MAX)
            .ok_or_else(too_large)?;
        let mut local = Vec::with_capacity(30 + name.len());
        local.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
        local.extend_from_slice(&20_u16.to_le_bytes()); // version needed
        local.extend_from_slice(&0_u16.to_le_bytes()); // flags
        local.extend_from_slice(&0_u16.to_le_bytes()); // method: stored
        local.extend_from_slice(&0_u16.to_le_bytes()); // time
        local.extend_from_slice(&DOS_DATE_1980_01_01.to_le_bytes());
        local.extend_from_slice(&crc.to_le_bytes());
        local.extend_from_slice(&size.to_le_bytes());
        local.extend_from_slice(&size.to_le_bytes());
        local.extend_from_slice(&name_len.to_le_bytes());
        local.extend_from_slice(&0_u16.to_le_bytes()); // extra
        local.extend_from_slice(name.as_bytes());

        let central = &mut self.central;
        central.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
        central.extend_from_slice(&((3_u16 << 8) | 20).to_le_bytes()); // made by unix
        central.extend_from_slice(&local[4..30]);
        central.extend_from_slice(&0_u16.to_le_bytes()); // comment
        central.extend_from_slice(&0_u16.to_le_bytes()); // disk
        central.extend_from_slice(&0_u16.to_le_bytes()); // internal attributes
        central.extend_from_slice(&(0o100_644_u32 << 16).to_le_bytes());
        central.extend_from_slice(&header_offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());

        self.offset += local.len() as u64 + data.len() as u64;
        self.parts.push(Bytes::from(local));
        if !data.is_empty() {
            self.parts.push(data);
        }
        Ok(())
    }

    fn finish(mut self) -> Result<(Vec<Bytes>, u64), Error> {
        let too_large = || anyhow::anyhow!("export zip exceeds the non-ZIP64 limits");
        let central_offset = u32::try_from(self.offset).map_err(|_| too_large())?;
        let central_size = u32::try_from(self.central.len()).map_err(|_| too_large())?;
        let mut tail = std::mem::take(&mut self.central);
        tail.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
        tail.extend_from_slice(&0_u16.to_le_bytes()); // this disk
        tail.extend_from_slice(&0_u16.to_le_bytes()); // central directory disk
        tail.extend_from_slice(&self.entries.to_le_bytes());
        tail.extend_from_slice(&self.entries.to_le_bytes());
        tail.extend_from_slice(&central_size.to_le_bytes());
        tail.extend_from_slice(&central_offset.to_le_bytes());
        tail.extend_from_slice(&0_u16.to_le_bytes()); // comment
        let len = self.offset + tail.len() as u64;
        self.parts.push(Bytes::from(tail));
        Ok((self.parts, len))
    }
}

/// 画像本体はローカルキャッシュから読み、無いものだけ DB から読む（画像は作成後に変わらない）。
/// 対象の投稿と画像の存在は毎回この問い合わせで確定する。
async fn export_posts_from_db(db: &sqlx::PgPool, user_id: &str) -> Result<Vec<Post>, Error> {
    Ok(sqlx::query_as(&format!(
        r#"
   SELECT {POST_COLUMNS}
   FROM posts p
   JOIN posting_windows w ON w.id = p.posting_window_id
   JOIN image_directory i ON i.id = p.image_id
   WHERE p.author_id = $1 AND p.deleted_at IS NULL
   ORDER BY p.posted_at, p.id
  "#
    ))
    .bind(user_id)
    .fetch_all(crate::db::history_db(db))
    .await?)
}

/// 投稿の順に画像本体を返す。初期画像は pack からまとめて読み（I7a）、残りはキャッシュを並行に読み、
/// 無いものだけを1回の問い合わせでまとめて DB から読む。
async fn load_images(
    db: &sqlx::PgPool,
    posts: &[Post],
    spilled: bool,
) -> Result<Vec<bytes::Bytes>, Error> {
    let ids: Vec<&str> = posts.iter().map(|post| post.image_id.as_str()).collect();
    // E1027：遠隔の枠で受けた export は、初期画像を asia2 の pack から読む（失敗・欠けは手元の pack で補う）
    let mut cached = if spilled {
        crate::image_pack::read_many_spilled(&ids).await
    } else {
        crate::image_pack::read_many(&ids).await
    };
    let from_cache = futures_util::future::join_all(posts.iter().zip(&cached).map(
        |(post, data)| async move {
            match data {
                Some(_) => None,
                None => crate::image_cache::read(&post.image_id)
                    .await
                    .map(bytes::Bytes::from),
            }
        },
    ))
    .await;
    for (slot, data) in cached.iter_mut().zip(from_cache) {
        if slot.is_none() {
            *slot = data;
        }
    }
    let missing: Vec<&str> = posts
        .iter()
        .zip(&cached)
        .filter(|(_, data)| data.is_none())
        .map(|(post, _)| post.image_id.as_str())
        .collect();
    let mut fetched: std::collections::HashMap<String, Vec<u8>> = std::collections::HashMap::new();
    if !missing.is_empty() {
        let rows: Vec<(String, Vec<u8>, bool)> = sqlx::query_as(
            "SELECT i.id, i.data, i.blob_external FROM image_directory d \
             JOIN image_objects i ON i.id=d.id AND i.created_at=d.created_at \
             WHERE d.id = ANY($1)",
        )
        .bind(&missing)
        .fetch_all(db)
        .await?;
        for (id, data, external) in rows {
            let data = crate::image_blob::resolve(db, &id, data, external).await?;
            // ISUREAL_IMAGE_CACHE_EXTERNAL=0 なら blob サービスの本体は派生キャッシュに書かない（image_api と同じ）
            if !external || crate::image_cache::caches_external() {
                crate::image_cache::write(&id, &data).await;
            }
            fetched.insert(id, data);
        }
    }
    posts
        .iter()
        .zip(cached)
        .map(|(post, data)| match data {
            Some(data) => Ok(data),
            None => fetched
                .remove(&post.image_id)
                .map(bytes::Bytes::from)
                .ok_or_else(|| anyhow::anyhow!("image not found: {}", post.image_id).into()),
        })
        .collect()
}

/// census 用：export の空き枠の数（枠の総数は ISUREAL_EXPORT_CONCURRENCY）
pub(crate) fn census() -> String {
    format!("export_free={}", EXPORT_PERMITS.available_permits())
}

/// 同時に作るエクスポートの数（1回で zip 全体＝画像合計を持つため、メモリの上限を守る）。
/// `ISUREAL_EXPORT_CONCURRENCY`（既定 3＝従来）。#51084 では export 666 回・平均 3.9 秒（uheader）で zip は平均 2MB・最大 6MB、
/// 投稿は平均約 130 件なので、1 本の作成（キャッシュ読み 16 件ずつ・DB の抜け分・zip）は I/O 待ちが主で、3 枠の待ち行列が
/// 時間の大半と見る。枠を増やしても 1 本あたりの保持は変わらず、合計は枠×（zip 約 2 倍＋チャンク）で収まる。
static EXPORT_PERMITS: std::sync::LazyLock<Arc<tokio::sync::Semaphore>> =
    std::sync::LazyLock::new(|| {
        let permits = std::env::var("ISUREAL_EXPORT_CONCURRENCY")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|permits| *permits > 0)
            .unwrap_or(3);
        Arc::new(tokio::sync::Semaphore::new(permits))
    });

/// E1027（P2D）：export の枠を取る。手元の枠（`ISUREAL_EXPORT_CONCURRENCY`）が空いていればそれを使う。埋まっていて、
/// 今日「遠隔の枠」（`ISUREAL_IMAGE_PACK_SPILL_EXPORTS`）が使えるなら、先に空いた方で受ける。
/// 戻り値の bool が true なら遠隔の枠で、その export の初期画像は asia2 の pack から読む。
/// 手元の枠の数は手元のディスクの取り合いで決めた値（E972）なので変えず、遠隔の枠は 2 台目のディスクの分だけ足す
async fn acquire_export_permit() -> Result<(tokio::sync::OwnedSemaphorePermit, bool), Error> {
    if let Ok(permit) = Arc::clone(&EXPORT_PERMITS).try_acquire_owned() {
        return Ok((permit, false));
    }
    let Some(spill) = crate::image_pack::export_spill_permits() else {
        let permit = Arc::clone(&EXPORT_PERMITS)
            .acquire_owned()
            .await
            .map_err(anyhow::Error::from)?;
        return Ok((permit, false));
    };
    tokio::select! {
        biased;
        permit = spill.acquire_owned() => Ok((permit.map_err(anyhow::Error::from)?, true)),
        permit = Arc::clone(&EXPORT_PERMITS).acquire_owned() => {
            Ok((permit.map_err(anyhow::Error::from)?, false))
        }
    }
}

/// 一度に読む画像の数
const EXPORT_CHUNK: usize = 16;

#[cfg(test)]
mod tests;
