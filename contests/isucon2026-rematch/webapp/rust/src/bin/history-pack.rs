//! P2：初期データの Memories を 1 ファイル（history pack）にまとめる CLI。DB は読むだけ。
//!
//!   history-pack build [--out PATH]   （既定 /home/isucon/webapp/history.pack）
//!       initial_data_boundary 以前の行から、削除されていない投稿（期間の local_date・on_time_deadline 付き）、
//!       現在の RealMoji（replaced_at・deleted_at が NULL）、削除されていないコメントを読み、作者ごとに並べて書く。
//!       PATH.tmp に書いて fsync してから rename する。正規の UUID でない ID があれば何も書かずに止まる。
//!   history-pack status [--out PATH]  件数を表示する。
//!
//! 接続は ISUREAL_DB_*（資格情報は表示しない）。走行と重ねない（posts・realmojis・comments を全件読む）。
//! アプリが読むのは ISUREAL_HISTORY_PACK=PATH を付けて再起動してから。
use std::collections::HashMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context, bail, ensure};
use chrono::{DateTime, NaiveDate, Utc};
use futures_util::TryStreamExt;
use isureal::history_pack::{
    AuthorRecord, Builder, CommentRecord, HistoryPack, PostRecord, RealmojiRecord, Span, date_days,
    uuid_value,
};
use sqlx::postgres::PgPoolOptions;
use bigdecimal::BigDecimal;
use sqlx::{PgPool, Row};

const BOUNDARY: &str = "(SELECT created_at FROM initial_data_boundary)";

fn options() -> anyhow::Result<(String, PathBuf)> {
    let mut arguments = std::env::args().skip(1);
    let command = arguments.next().unwrap_or_else(|| "status".to_owned());
    let mut out = PathBuf::from("/home/isucon/webapp/history.pack");
    while let Some(argument) = arguments.next() {
        match argument.as_str() {
            "--out" => out = PathBuf::from(arguments.next().context("--out needs a path")?),
            other => bail!("unknown argument {other}"),
        }
    }
    Ok((command, out))
}

async fn connect() -> anyhow::Result<PgPool> {
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&isureal::config_from_env().database_dsn())
        .await
        .map_err(|_| anyhow::anyhow!("database connection failed; nothing written"))?;
    sqlx::query("SET statement_timeout = '300s'")
        .execute(&pool)
        .await?;
    Ok(pool)
}

fn id(row: &sqlx::postgres::PgRow, column: &str) -> anyhow::Result<u128> {
    let text: String = row.try_get(column)?;
    uuid_value(&text).with_context(|| format!("{column} is not a canonical UUID: {text}"))
}

fn micros(row: &sqlx::postgres::PgRow, column: &str) -> anyhow::Result<i64> {
    Ok(row.try_get::<DateTime<Utc>, _>(column)?.timestamp_micros())
}

fn number(row: &sqlx::postgres::PgRow, column: &str) -> anyhow::Result<f64> {
    let value: Option<BigDecimal> = row.try_get(column)?;
    Ok(isureal::db::numeric_to_f64(value).unwrap_or(f64::NAN))
}

async fn build(db: &PgPool) -> anyhow::Result<HistoryPack> {
    let mut builder = Builder::default();
    // 投稿：作者ごと、(posted_at, id) の昇順
    let mut posts: Vec<(u128, PostRecord)> = Vec::new();
    let sql = format!(
        "SELECT p.id, p.author_id, p.posting_window_id, p.image_id, p.caption, p.visibility, \
         p.location_kind, p.latitude, p.longitude, p.locality, p.posted_at, w.on_time_deadline, w.local_date \
         FROM posts p JOIN posting_windows w ON w.id = p.posting_window_id \
         WHERE p.deleted_at IS NULL AND p.created_at <= {BOUNDARY}"
    );
    let mut rows = sqlx::query(&sql).fetch(db);
    while let Some(row) = rows.try_next().await? {
        let caption: String = row.try_get("caption")?;
        let locality: Option<String> = row.try_get("locality")?;
        let visibility: String = row.try_get("visibility")?;
        let kind: String = row.try_get("location_kind")?;
        let date: NaiveDate = row.try_get("local_date")?;
        let record = PostRecord {
            id: id(&row, "id")?,
            window: id(&row, "posting_window_id")?,
            image: id(&row, "image_id")?,
            posted_at: micros(&row, "posted_at")?,
            on_time_deadline: micros(&row, "on_time_deadline")?,
            date: date_days(date),
            visibility: builder.symbol(&visibility)?,
            location_kind: builder.symbol(&kind)?,
            latitude: number(&row, "latitude")?,
            longitude: number(&row, "longitude")?,
            locality: builder.string(locality.as_deref())?,
            caption: builder.string(Some(&caption))?,
            realmojis: Span::default(),
            comments: Span::default(),
        };
        posts.push((id(&row, "author_id")?, record));
    }
    drop(rows);
    posts.sort_by_key(|(author, post)| (*author, post.posted_at, post.id));

    // RealMoji：投稿ごと、(created_at, id) の降順
    let mut realmojis: HashMap<u128, Vec<RealmojiRecord>> = HashMap::new();
    let sql = format!(
        "SELECT r.id, r.post_id, r.reactor_id, r.image_id, r.reaction_type, r.created_at FROM realmojis r \
         WHERE r.replaced_at IS NULL AND r.deleted_at IS NULL AND r.created_at <= {BOUNDARY}"
    );
    let mut rows = sqlx::query(&sql).fetch(db);
    while let Some(row) = rows.try_next().await? {
        let reaction_type: String = row.try_get("reaction_type")?;
        realmojis.entry(id(&row, "post_id")?).or_default().push(RealmojiRecord {
            id: id(&row, "id")?,
            image: id(&row, "image_id")?,
            reactor: id(&row, "reactor_id")?,
            created_at: micros(&row, "created_at")?,
            reaction_type: builder.symbol(&reaction_type)?,
        });
    }
    drop(rows);

    // コメント：投稿ごと、(created_at, id) の昇順
    let mut comments: HashMap<u128, Vec<CommentRecord>> = HashMap::new();
    let sql = format!(
        "SELECT c.id, c.post_id, c.author_id, c.body, c.created_at FROM comments c \
         WHERE c.deleted_at IS NULL AND c.created_at <= {BOUNDARY}"
    );
    let mut rows = sqlx::query(&sql).fetch(db);
    while let Some(row) = rows.try_next().await? {
        let body: String = row.try_get("body")?;
        comments.entry(id(&row, "post_id")?).or_default().push(CommentRecord {
            id: id(&row, "id")?,
            author: id(&row, "author_id")?,
            created_at: micros(&row, "created_at")?,
            body: builder.string(Some(&body))?,
        });
    }
    drop(rows);

    let pack = builder.pack_mut();
    let mut current: Option<(u128, u32)> = None;
    for (author, mut post) in posts {
        let index = u32::try_from(pack.posts.len())?;
        if current.is_none_or(|(previous, _)| previous != author) {
            pack.authors.push(AuthorRecord {
                author,
                posts: Span {
                    start: index,
                    len: 0,
                },
            });
            current = Some((author, index));
        }
        pack.authors.last_mut().expect("pushed above").posts.len += 1;
        if let Some(mut list) = realmojis.remove(&post.id) {
            list.sort_by_key(|r| std::cmp::Reverse((r.created_at, r.id)));
            post.realmojis = Span {
                start: u32::try_from(pack.realmojis.len())?,
                len: u32::try_from(list.len())?,
            };
            pack.realmojis.extend(list);
        }
        if let Some(mut list) = comments.remove(&post.id) {
            list.sort_by_key(|c| (c.created_at, c.id));
            post.comments = Span {
                start: u32::try_from(pack.comments.len())?,
                len: u32::try_from(list.len())?,
            };
            pack.comments.extend(list);
        }
        pack.posts.push(post);
    }
    // 削除された投稿・境界より後の投稿への反応は使わない（SQL 版も投稿が無ければ返さない）
    Ok(builder.finish())
}

fn write_atomically(pack: &HistoryPack, out: &Path) -> anyhow::Result<()> {
    let tmp = out.with_extension("pack.tmp");
    let mut file = File::create(&tmp).with_context(|| format!("create {}", tmp.display()))?;
    pack.write_to(&mut file)?;
    file.flush()?;
    file.sync_all()?;
    drop(file);
    // 書いたものを読み直して確かめてから置き換える
    let data = fs::read(&tmp)?;
    let read = HistoryPack::read_from(&data)?;
    ensure!(read.posts.len() == pack.posts.len(), "verify failed");
    fs::rename(&tmp, out)?;
    if let Some(parent) = out.parent() {
        File::open(parent)?.sync_all()?;
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    let (command, out) = options()?;
    match command.as_str() {
        "build" => {
            let started = Instant::now();
            let db = connect().await?;
            let pack = build(&db).await?;
            write_atomically(&pack, &out)?;
            println!(
                "history-pack: wrote {} authors={} posts={} realmojis={} comments={} strings={}B in {:.1}s",
                out.display(),
                pack.authors.len(),
                pack.posts.len(),
                pack.realmojis.len(),
                pack.comments.len(),
                pack.strings.len(),
                started.elapsed().as_secs_f64()
            );
        }
        "status" => {
            let pack = HistoryPack::read_from(&fs::read(&out)?)?;
            println!(
                "history-pack: {} authors={} posts={} realmojis={} comments={}",
                out.display(),
                pack.authors.len(),
                pack.posts.len(),
                pack.realmojis.len(),
                pack.comments.len()
            );
        }
        other => bail!("unknown command {other} (build|status)"),
    }
    Ok(())
}
