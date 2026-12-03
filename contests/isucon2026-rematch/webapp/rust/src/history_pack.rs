//! P2（利用者の依頼、2026-11-09）：初期データの Memories を 1 ファイル（history pack）に詰め、持ち主（asia1）が
//! asia2 へ中継せずに返す。E442（`ISUREAL_MEMORIES_MEM=1`）の失敗（asia1 の RSS 2.45GB、作者ごとの全履歴の SQL、
//! 要求ごとの複製と全体の Mutex）を、次の形で避ける。
//!
//! - **データ**：`history-pack build`（CLI）が、初期データの境界（`initial_data_boundary`）以前の行から、削除されていない
//!   投稿・現在の RealMoji・削除されていないコメントを固定長の記録で書く。初期化（reset.sql）は境界より後の行を消すだけ
//!   なので、境界以前の行は「初期化の直後に SQL 版が返す値」と同じ。ID は u128、文字列は 1 本の領域（約 130MB）。
//! - **読み込み**：起動時に別スレッドで 1 回だけ読み、以後は不変（`OnceLock`）。ロックを取らずに並行して読む。
//! - **判定**：欧米の履歴の複製と同じ。走行中に投稿した作者の、走行の日付を含む期間は使わない（呼び出し側が中継）。
//!   選んだ投稿に走行中に読み直された投稿（`gone_posts`：削除・RealMoji・コメントの変更）があれば使わない（SQL 版へ）。
//! - **利用者**：作者・反応した人・コメントの作者の表示名・プロフィール画像・状態は、持ち主のメモリの現在の値を使う
//!   （SQL 版の `u.status = 'active'` と同じく、退会した利用者は外す）。
//!
//! 有効にするのは `ISUREAL_HISTORY_PACK=PATH`（未設定なら何もしない）。
use std::collections::HashMap;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::rc::Rc;
use std::sync::OnceLock;

use anyhow::{Context, ensure};
use chrono::{DateTime, NaiveDate, Utc};
use uuid::Uuid;

use crate::interaction_api::comment::CreateCommentResponse;
use crate::memory_api::{GetMemoriesResponse, MemoryPostResponse};
use crate::post_model::{Post, PostLocation};
use crate::interaction_api::realmoji::ReplaceRealMojiResponse;
use crate::relationship_list_api::new_relationship_user_response;
use crate::user::User;

mod records;

const MAGIC: &[u8; 8] = b"ISUHIST1";
const PAGE_SIZE: usize = 50;
const EMBED_LIMIT: usize = 50;
/// 文字列の参照で「値なし」（locality の NULL）を表す長さ
const NONE_LEN: u32 = u32::MAX;

/// 文字列の領域の位置
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Str {
    pub offset: u32,
    pub len: u32,
}

/// 記録の配列の範囲
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Span {
    pub start: u32,
    pub len: u32,
}

impl Span {
    fn range(self) -> std::ops::Range<usize> {
        self.start as usize..(self.start + self.len) as usize
    }
}

/// 投稿 1 件。作者ごとに (posted_at, id) の昇順で並ぶ（応答は逆順に読む）
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PostRecord {
    pub id: u128,
    pub window: u128,
    pub image: u128,
    pub posted_at: i64,
    pub on_time_deadline: i64,
    /// 期間の local_date（1970-01-01 からの日数）
    pub date: i32,
    pub visibility: u16,
    pub location_kind: u16,
    /// NaN は値なし
    pub latitude: f64,
    pub longitude: f64,
    pub locality: Str,
    pub caption: Str,
    /// (created_at, id) の降順（SQL 版の ORDER BY r.created_at DESC, r.id DESC）
    pub realmojis: Span,
    /// (created_at, id) の昇順（SQL 版の ORDER BY c.created_at, c.id）
    pub comments: Span,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RealmojiRecord {
    pub id: u128,
    pub image: u128,
    pub reactor: u128,
    pub created_at: i64,
    pub reaction_type: u16,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CommentRecord {
    pub id: u128,
    pub author: u128,
    pub created_at: i64,
    pub body: Str,
}

/// 作者 1 人の投稿の範囲
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AuthorRecord {
    pub author: u128,
    pub posts: Span,
}

/// ファイルの中身（CLI が組み立てて書き、アプリが読む）
#[derive(Debug, Default, PartialEq)]
pub struct HistoryPack {
    /// visibility・location_kind・reaction_type の値（種類が少ない文字列）
    pub symbols: Vec<String>,
    pub strings: String,
    pub authors: Vec<AuthorRecord>,
    pub posts: Vec<PostRecord>,
    pub realmojis: Vec<RealmojiRecord>,
    pub comments: Vec<CommentRecord>,
    /// 最終盤の asia1 のメモリの圧迫（main の依頼）：文字列の領域（約 130MB）をファイルの写像で持つとき（`read_mapped`）。
    /// 写像のページはファイルのページキャッシュなので、圧迫のときに捨てて読み直せる（ヒープの複製は捨てられない）
    pub mapped: Option<MappedStrings>,
}

/// pack のファイルの写像の中の文字列の領域（読み込みで UTF-8 を確かめた範囲）
pub struct MappedStrings {
    map: std::sync::Arc<crate::image_pack::Mapping>,
    range: std::ops::Range<usize>,
}

impl MappedStrings {
    fn as_str(&self) -> &str {
        // SAFETY：read_mapped で同じ範囲を std::str::from_utf8 で確かめた。写像は読み取り専用で、pack の作り直しは rename
        unsafe { std::str::from_utf8_unchecked(&self.map.as_slice()[self.range.clone()]) }
    }
}

impl std::fmt::Debug for MappedStrings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "MappedStrings({} bytes)", self.range.len())
    }
}

impl PartialEq for MappedStrings {
    fn eq(&self, other: &Self) -> bool {
        self.as_str() == other.as_str()
    }
}

/// 組み立て（CLI）：文字列と種類の少ない値を詰める
#[derive(Default)]
pub struct Builder {
    pack: HistoryPack,
    symbols: HashMap<String, u16>,
}

impl Builder {
    pub fn symbol(&mut self, value: &str) -> anyhow::Result<u16> {
        if let Some(index) = self.symbols.get(value) {
            return Ok(*index);
        }
        let index = u16::try_from(self.pack.symbols.len()).context("too many symbols")?;
        self.pack.symbols.push(value.to_owned());
        self.symbols.insert(value.to_owned(), index);
        Ok(index)
    }

    pub fn string(&mut self, value: Option<&str>) -> anyhow::Result<Str> {
        let Some(value) = value else {
            return Ok(Str {
                offset: 0,
                len: NONE_LEN,
            });
        };
        let offset = u32::try_from(self.pack.strings.len()).context("strings exceed 4GiB")?;
        let len = u32::try_from(value.len()).context("string too long")?;
        ensure!(len != NONE_LEN, "string too long");
        self.pack.strings.push_str(value);
        Ok(Str { offset, len })
    }

    pub fn pack_mut(&mut self) -> &mut HistoryPack {
        &mut self.pack
    }

    pub fn finish(self) -> HistoryPack {
        self.pack
    }
}

/// 正規の UUID 文字列（小文字・ハイフン付き）だけを u128 にする。それ以外の ID は pack に入れられない（CLI が止まる）
pub fn uuid_value(id: &str) -> Option<u128> {
    crate::image_pack::canonical_uuid(id)
}

fn uuid_text(value: u128) -> String {
    Uuid::from_u128(value).hyphenated().to_string()
}

fn micros_time(value: i64) -> DateTime<Utc> {
    DateTime::from_timestamp_micros(value).unwrap_or_default()
}

fn option_f64(value: f64) -> Option<f64> {
    (!value.is_nan()).then_some(value)
}

/// 1970-01-01 からの日数
pub fn date_days(date: NaiveDate) -> i32 {
    (date - NaiveDate::default()).num_days() as i32
}

// ---- ファイル形式（リトルエンディアン、固定長） ----

struct Out<W: Write>(W);

impl<W: Write> Out<W> {
    fn bytes(&mut self, value: &[u8]) -> std::io::Result<()> {
        self.0.write_all(value)
    }
    fn u16(&mut self, value: u16) -> std::io::Result<()> {
        self.bytes(&value.to_le_bytes())
    }
    fn u32(&mut self, value: u32) -> std::io::Result<()> {
        self.bytes(&value.to_le_bytes())
    }
    fn u64(&mut self, value: u64) -> std::io::Result<()> {
        self.bytes(&value.to_le_bytes())
    }
    fn i32(&mut self, value: i32) -> std::io::Result<()> {
        self.bytes(&value.to_le_bytes())
    }
    fn i64(&mut self, value: i64) -> std::io::Result<()> {
        self.bytes(&value.to_le_bytes())
    }
    fn u128(&mut self, value: u128) -> std::io::Result<()> {
        self.bytes(&value.to_le_bytes())
    }
    fn f64(&mut self, value: f64) -> std::io::Result<()> {
        self.bytes(&value.to_bits().to_le_bytes())
    }
    fn text(&mut self, value: &str) -> std::io::Result<()> {
        self.u64(value.len() as u64)?;
        self.bytes(value.as_bytes())
    }
    fn str_ref(&mut self, value: Str) -> std::io::Result<()> {
        self.u32(value.offset)?;
        self.u32(value.len)
    }
    fn span(&mut self, value: Span) -> std::io::Result<()> {
        self.u32(value.start)?;
        self.u32(value.len)
    }
}

/// 読み手。長さは残りのバイト数で上限を確かめてから確保する（壊れたファイルで大きな確保をしない）
struct In<'a> {
    data: &'a [u8],
}

impl<'a> In<'a> {
    fn take(&mut self, len: usize) -> anyhow::Result<&'a [u8]> {
        ensure!(self.data.len() >= len, "truncated history pack");
        let (head, tail) = self.data.split_at(len);
        self.data = tail;
        Ok(head)
    }
    fn array<const N: usize>(&mut self) -> anyhow::Result<[u8; N]> {
        Ok(self.take(N)?.try_into().expect("length checked"))
    }
    fn u16(&mut self) -> anyhow::Result<u16> {
        Ok(u16::from_le_bytes(self.array()?))
    }
    fn u32(&mut self) -> anyhow::Result<u32> {
        Ok(u32::from_le_bytes(self.array()?))
    }
    fn u64(&mut self) -> anyhow::Result<u64> {
        Ok(u64::from_le_bytes(self.array()?))
    }
    fn i32(&mut self) -> anyhow::Result<i32> {
        Ok(i32::from_le_bytes(self.array()?))
    }
    fn i64(&mut self) -> anyhow::Result<i64> {
        Ok(i64::from_le_bytes(self.array()?))
    }
    fn u128(&mut self) -> anyhow::Result<u128> {
        Ok(u128::from_le_bytes(self.array()?))
    }
    fn f64(&mut self) -> anyhow::Result<f64> {
        Ok(f64::from_bits(u64::from_le_bytes(self.array()?)))
    }
    fn count(&mut self, record_size: usize) -> anyhow::Result<usize> {
        let count = usize::try_from(self.u64()?)?;
        ensure!(
            count.saturating_mul(record_size) <= self.data.len(),
            "history pack count exceeds file"
        );
        Ok(count)
    }
    fn text(&mut self) -> anyhow::Result<String> {
        let len = self.count(1)?;
        Ok(std::str::from_utf8(self.take(len)?)?.to_owned())
    }
    fn str_ref(&mut self) -> anyhow::Result<Str> {
        Ok(Str {
            offset: self.u32()?,
            len: self.u32()?,
        })
    }
    fn span(&mut self) -> anyhow::Result<Span> {
        Ok(Span {
            start: self.u32()?,
            len: self.u32()?,
        })
    }
}

const POST_SIZE: usize = 16 * 3 + 8 * 2 + 4 + 2 * 2 + 8 * 2 + 8 * 4;
const REALMOJI_SIZE: usize = 16 * 3 + 8 + 2;
const COMMENT_SIZE: usize = 16 * 2 + 8 + 8;
const AUTHOR_SIZE: usize = 16 + 8;

impl HistoryPack {
    pub fn write_to(&self, writer: impl Write) -> std::io::Result<()> {
        let mut out = Out(BufWriter::new(writer));
        out.bytes(MAGIC)?;
        out.u64(self.symbols.len() as u64)?;
        for symbol in &self.symbols {
            out.text(symbol)?;
        }
        out.text(&self.strings)?;
        out.u64(self.authors.len() as u64)?;
        for author in &self.authors {
            out.u128(author.author)?;
            out.span(author.posts)?;
        }
        out.u64(self.posts.len() as u64)?;
        for post in &self.posts {
            out.u128(post.id)?;
            out.u128(post.window)?;
            out.u128(post.image)?;
            out.i64(post.posted_at)?;
            out.i64(post.on_time_deadline)?;
            out.i32(post.date)?;
            out.u16(post.visibility)?;
            out.u16(post.location_kind)?;
            out.f64(post.latitude)?;
            out.f64(post.longitude)?;
            out.str_ref(post.locality)?;
            out.str_ref(post.caption)?;
            out.span(post.realmojis)?;
            out.span(post.comments)?;
        }
        out.u64(self.realmojis.len() as u64)?;
        for realmoji in &self.realmojis {
            out.u128(realmoji.id)?;
            out.u128(realmoji.image)?;
            out.u128(realmoji.reactor)?;
            out.i64(realmoji.created_at)?;
            out.u16(realmoji.reaction_type)?;
        }
        out.u64(self.comments.len() as u64)?;
        for comment in &self.comments {
            out.u128(comment.id)?;
            out.u128(comment.author)?;
            out.i64(comment.created_at)?;
            out.str_ref(comment.body)?;
        }
        out.bytes(MAGIC)?;
        out.0.flush()
    }

    pub fn read_from(data: &[u8]) -> anyhow::Result<Self> {
        let (pack, _) = Self::parse(data, true)?;
        pack.validate()?;
        Ok(pack)
    }

    /// 最終盤のメモリの圧迫（main の依頼）：pack のファイルを読み取り専用で写像し、記録（固定長）だけをヒープへ読み、
    /// 文字列の領域は写像のページを直接指す（従来は 188MB をヒープへ読み込み、文字列の約 130MB を複製して持ち続けた）
    pub fn read_mapped(path: &Path) -> anyhow::Result<Self> {
        let file = std::fs::File::open(path)?;
        let len = file.metadata()?.len();
        let map = std::sync::Arc::new(crate::image_pack::map_file(&file, len)?);
        let (mut pack, range) = Self::parse(map.as_slice(), false)?;
        std::str::from_utf8(&map.as_slice()[range.clone()]).context("history pack strings are not UTF-8")?;
        pack.mapped = Some(MappedStrings { map, range });
        pack.validate()?;
        Ok(pack)
    }

    /// 読む。`keep_strings` が false なら文字列の領域は複製せず、その範囲を返す
    fn parse(data: &[u8], keep_strings: bool) -> anyhow::Result<(Self, std::ops::Range<usize>)> {
        let mut input = In { data };
        ensure!(input.take(8)? == MAGIC, "not a history pack");
        let symbols = (0..input.count(8)?)
            .map(|_| input.text())
            .collect::<anyhow::Result<Vec<_>>>()?;
        let strings_len = input.count(1)?;
        let strings_start = data.len() - input.data.len();
        let strings_bytes = input.take(strings_len)?;
        let strings = if keep_strings {
            std::str::from_utf8(strings_bytes)?.to_owned()
        } else {
            String::new()
        };
        let strings_range = strings_start..strings_start + strings_len;
        let authors = (0..input.count(AUTHOR_SIZE)?)
            .map(|_| {
                Ok(AuthorRecord {
                    author: input.u128()?,
                    posts: input.span()?,
                })
            })
            .collect::<anyhow::Result<Vec<_>>>()?;
        let posts = (0..input.count(POST_SIZE)?)
            .map(|_| PostRecord::read(&mut input))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let realmojis = (0..input.count(REALMOJI_SIZE)?)
            .map(|_| RealmojiRecord::read(&mut input))
            .collect::<anyhow::Result<Vec<_>>>()?;
        let comments = (0..input.count(COMMENT_SIZE)?)
            .map(|_| CommentRecord::read(&mut input))
            .collect::<anyhow::Result<Vec<_>>>()?;
        ensure!(input.take(8)? == MAGIC, "history pack trailer missing");
        ensure!(input.data.is_empty(), "trailing bytes in history pack");
        let pack = Self {
            symbols,
            strings,
            authors,
            posts,
            realmojis,
            comments,
            mapped: None,
        };
        Ok((pack, strings_range))
    }

    /// 文字列の領域（写像があればそちら）
    fn all_strings(&self) -> &str {
        self.mapped.as_ref().map_or(self.strings.as_str(), MappedStrings::as_str)
    }

    /// 参照（範囲・文字列・種類）がすべて内側にあることを確かめる（応答の時に添字の検査を省ける）
    fn validate(&self) -> anyhow::Result<()> {
        let symbol = |index: u16| (index as usize) < self.symbols.len();
        let strings = self.all_strings();
        let text = |value: Str| {
            value.len == NONE_LEN
                || (value.offset as usize)
                    .checked_add(value.len as usize)
                    .is_some_and(|end| {
                        end <= strings.len()
                            && strings.is_char_boundary(value.offset as usize)
                            && strings.is_char_boundary(end)
                    })
        };
        let within = |span: Span, len: usize| {
            (span.start as usize)
                .checked_add(span.len as usize)
                .is_some_and(|end| end <= len)
        };
        for author in &self.authors {
            ensure!(within(author.posts, self.posts.len()), "author span out of range");
        }
        for post in &self.posts {
            ensure!(symbol(post.visibility) && symbol(post.location_kind), "bad post symbol");
            ensure!(text(post.locality) && text(post.caption), "bad post text");
            ensure!(within(post.realmojis, self.realmojis.len()), "realmoji span out of range");
            ensure!(within(post.comments, self.comments.len()), "comment span out of range");
        }
        for realmoji in &self.realmojis {
            ensure!(symbol(realmoji.reaction_type), "bad realmoji symbol");
        }
        for comment in &self.comments {
            ensure!(text(comment.body), "bad comment text");
        }
        Ok(())
    }

    fn text(&self, value: Str) -> Option<&str> {
        (value.len != NONE_LEN)
            .then(|| &self.all_strings()[value.offset as usize..(value.offset + value.len) as usize])
    }
}

// ---- アプリ側：読み込みと応答 ----

/// 読み込んだ pack と、作者の ID から投稿の範囲を引く表
pub struct Loaded {
    pack: HistoryPack,
    authors: HashMap<u128, Span>,
    // 有効時は pack の固定記録 Vec を保持せず、検証済みの写像から読み出す。
    records: Option<records::MappedRecords>,
}

static LOADED: OnceLock<Loaded> = OnceLock::new();

mod borrowed_json;
pub(crate) use borrowed_json::memories_json;

impl Loaded {
    fn read_mapped_records(path: &Path) -> anyhow::Result<Self> {
        // 最初に従来と同じ全件の参照・UTF-8・範囲検証を行う。
        let mut pack = HistoryPack::read_mapped(path)?;
        let records = records::MappedRecords::new(&pack)?;
        pack.posts = Vec::new();
        pack.realmojis = Vec::new();
        pack.comments = Vec::new();
        let mut loaded = Self::new(pack);
        loaded.records = Some(records);
        Ok(loaded)
    }

    pub fn new(pack: HistoryPack) -> Self {
        let authors = pack
            .authors
            .iter()
            .map(|author| (author.author, author.posts))
            .collect();
        Self {
            pack,
            authors,
            records: None,
        }
    }

    /// 作者の [start, end) の投稿位置を新しい順に最大 51 件（51 件目は has_more の判定用）。
    /// cursor は (posted_at, id) より前（SQL 版の `(p.posted_at, p.id) < ($4, $5)`。正規の UUID の文字列の大小は
    /// u128 の大小と同じ）
    pub fn select(
        &self,
        author: u128,
        start: NaiveDate,
        end: NaiveDate,
        before: Option<(i64, u128)>,
    ) -> Vec<usize> {
        let (start, end) = (date_days(start), date_days(end));
        self.author_post_indices(author)
            .rev()
            .filter(|index| {
                let post = self.post_record(*index);
                post.date >= start
                    && post.date < end
                    && before.is_none_or(|before| (post.posted_at, post.id) < before)
            })
            .take(PAGE_SIZE + 1)
            .collect()
    }

    /// 作者の投稿すべてを (posted_at, id) の昇順で（export の SQL 版の `ORDER BY p.posted_at, p.id`）
    pub fn author_posts(
        &self,
        author: u128,
    ) -> impl DoubleEndedIterator<Item = PostRecord> + ExactSizeIterator + Clone + '_ {
        self.author_post_indices(author)
            .map(|index| self.post_record(index))
    }

    fn author_post_indices(&self, author: u128) -> std::ops::Range<usize> {
        self.authors
            .get(&author)
            .map_or(0..0, |span| span.range())
    }

    fn post_record(&self, index: usize) -> PostRecord {
        self.records.as_ref().map_or_else(
            || self.pack.posts[index],
            |records| records.post(index),
        )
    }

    fn realmojis(&self, span: Span) -> impl Iterator<Item = RealmojiRecord> + '_ {
        span.range().map(|index| {
            self.records.as_ref().map_or_else(
                || self.pack.realmojis[index],
                |records| records.realmoji(index),
            )
        })
    }

    fn comments(&self, span: Span) -> impl Iterator<Item = CommentRecord> + '_ {
        span.range().map(|index| {
            self.records.as_ref().map_or_else(
                || self.pack.comments[index],
                |records| records.comment(index),
            )
        })
    }

    fn record_counts(&self) -> (usize, usize, usize) {
        self.records.as_ref().map_or_else(
            || {
                (
                    self.pack.posts.len(),
                    self.pack.realmojis.len(),
                    self.pack.comments.len(),
                )
            },
            records::MappedRecords::counts,
        )
    }

    fn post(&self, record: &PostRecord, author_id: &str) -> Post {
        let pack = &self.pack;
        Post {
            id: uuid_text(record.id),
            author_id: author_id.to_owned(),
            posting_window_id: uuid_text(record.window),
            image_id: uuid_text(record.image),
            caption: pack.text(record.caption).unwrap_or_default().to_owned(),
            visibility: pack.symbols[record.visibility as usize].clone(),
            post_location: PostLocation {
                kind: pack.symbols[record.location_kind as usize].clone(),
                latitude: option_f64(record.latitude),
                longitude: option_f64(record.longitude),
                locality: pack.text(record.locality).map(str::to_owned),
            },
            posted_at: micros_time(record.posted_at),
            on_time_deadline: micros_time(record.on_time_deadline),
            window_ended_at: None,
        }
    }
}

/// 起動時に別スレッドで読む（`ISUREAL_HISTORY_PACK`）。読めなければ記録して無効のまま（SQL 版・中継のまま）
pub fn start_loading() {
    let Some(path) = std::env::var_os("ISUREAL_HISTORY_PACK").filter(|value| !value.is_empty())
    else {
        return;
    };
    std::thread::spawn(move || {
        let started = std::time::Instant::now();
        // 最終盤のメモリの圧迫（main の依頼）：ISUREAL_HISTORY_PACK_MMAP=1 なら文字列の領域を写像のまま使う
        let mapped = std::env::var("ISUREAL_HISTORY_PACK_MMAP").as_deref() == Ok("1");
        let loaded = (|| -> anyhow::Result<Loaded> {
            if std::env::var("ISUREAL_HISTORY_PACK_RECORDS_MMAP").as_deref() == Ok("1") {
                return Loaded::read_mapped_records(Path::new(&path));
            }
            if mapped {
                return HistoryPack::read_mapped(Path::new(&path)).map(Loaded::new);
            }
            let mut data = Vec::new();
            BufReader::new(std::fs::File::open(Path::new(&path))?).read_to_end(&mut data)?;
            HistoryPack::read_from(&data).map(Loaded::new)
        })();
        match loaded {
            Ok(loaded) => {
                let (posts, realmojis, comments) = loaded.record_counts();
                let message = format!(
                    "history pack ready: authors={} posts={} realmojis={} comments={} strings_mapped={} records_mapped={} elapsed_ms={}",
                    loaded.authors.len(),
                    posts,
                    realmojis,
                    comments,
                    loaded.pack.mapped.is_some(),
                    loaded.records.is_some(),
                    started.elapsed().as_millis()
                );
                let _ = LOADED.set(loaded);
                crate::logger::warn(&message);
            }
            Err(err) => crate::logger::warn(&format!("history pack disabled: {err:#}")),
        }
    });
}

pub fn loaded() -> Option<&'static Loaded> {
    LOADED.get()
}

/// census：読み込んだ pack の大きさ（記録の件数と文字列のバイト数、写像か）
pub fn census() -> String {
    let Some(loaded) = loaded() else {
        return "history_pack=-".to_owned();
    };
    let pack = &loaded.pack;
    let (posts, realmojis, comments) = loaded.record_counts();
    format!(
        "history_pack=posts:{}/realmojis:{}/comments:{}/strings:{}MB/mapped:{}/records_mapped:{}",
        posts,
        realmojis,
        comments,
        pack.all_strings().len() >> 20,
        pack.mapped.is_some(),
        loaded.records.is_some(),
    )
}

/// 前段（中継）が見る：この利用者・期間の Memories を pack で答えられる見込みか。
/// 走行中に投稿した作者の、走行の日付を含む期間は初期データに無いので false（asia2 へ中継）
pub fn can_answer(user_id: &str, start: NaiveDate, end: NaiveDate) -> bool {
    let (Some(_), Some(state)) = (loaded(), crate::state::owner()) else {
        return false;
    };
    !(state.changed_in_run(user_id) && state.run_dates_overlap(start, end))
}

/// 持ち主のメモリの現在の利用者（退会・不明なら None）。画像の署名の鍵も付ける
fn current_user<'a>(
    state: &crate::state::OwnerState,
    cache: &'a mut HashMap<u128, Option<Rc<User>>>,
    id: u128,
) -> Option<&'a Rc<User>> {
    cache
        .entry(id)
        .or_insert_with(|| {
            let mut user = state.user(&uuid_text(id))?;
            user.set_image_key().ok()?;
            Some(Rc::new(user))
        })
        .as_ref()
}

// pack の固定長の記録から、返すフィールドだけを確保する。一時的な DB モデルの
// post_id/author_id や、応答へ複製してすぐ捨てる本文・ID は作らない。
fn packed_realmoji_response(
    pack: &HistoryPack,
    record: &RealmojiRecord,
    user: &User,
) -> ReplaceRealMojiResponse {
    ReplaceRealMojiResponse {
        id: uuid_text(record.id),
        reactor: new_relationship_user_response(user),
        reaction_type: pack.symbols[record.reaction_type as usize].clone(),
        image_url: crate::image_signature::signed_image_url(&user.image_key, &uuid_text(record.image)),
        created_at: micros_time(record.created_at),
    }
}

fn packed_comment_response(
    pack: &HistoryPack,
    record: &CommentRecord,
    user: &User,
) -> CreateCommentResponse {
    CreateCommentResponse {
        id: uuid_text(record.id),
        author: new_relationship_user_response(user),
        body: pack.text(record.body).unwrap_or_default().to_owned(),
        created_at: micros_time(record.created_at),
    }
}

/// pack で Memories のページを作る。使えないとき（pack が無い・走行中の変更に当たる・cursor が正規の UUID でない）は
/// None で、呼び出し側は SQL 版で答える。ページングの形の検査（invalid_pagination）は呼び出し側で済ませる
pub fn memories(
    user_id: &str,
    start: NaiveDate,
    end: NaiveDate,
    before_at: Option<DateTime<Utc>>,
    before_id: &str,
) -> Option<GetMemoriesResponse> {
    let loaded = loaded()?;
    let state = crate::state::owner()?;
    memories_from(loaded, state, user_id, start, end, before_at, before_id)
}

fn memories_from(
    loaded: &Loaded,
    state: &crate::state::OwnerState,
    user_id: &str,
    start: NaiveDate,
    end: NaiveDate,
    before_at: Option<DateTime<Utc>>,
    before_id: &str,
) -> Option<GetMemoriesResponse> {
    let (author_id, page) = unchanged_page(loaded, state, user_id, start, end, before_at, before_id)?;
    let mut users = HashMap::new();
    let mut response = GetMemoriesResponse::default();
    // 投稿者だけは埋め込みの利用者を cache に足す間も使うので、Rc を複製して持つ（User は複製しない）
    let Some(author) = current_user(state, &mut users, author_id).cloned() else {
        crate::phase::MEMORIES_PACK.record(std::time::Duration::ZERO);
        return Some(response);
    };
    let post_responses = crate::post_api::PostResponseBuilder::new(&author, page.len().min(PAGE_SIZE));
    response.has_more = page.len() > PAGE_SIZE;
    let pack = &loaded.pack;
    for index in page.into_iter().take(PAGE_SIZE) {
        let record = loaded.post_record(index);
        let post = loaded.post(&record, user_id);
        let mut item = MemoryPostResponse {
            create_post_response: post_responses.build_owned(post),
            realmojis: Vec::new(),
            comments: Vec::new(),
        };
        for realmoji in loaded.realmojis(record.realmojis) {
            if item.realmojis.len() >= EMBED_LIMIT {
                break;
            }
            let Some(reactor) = current_user(state, &mut users, realmoji.reactor) else {
                continue;
            };
            item.realmojis
                .push(packed_realmoji_response(pack, &realmoji, reactor));
        }
        for comment in loaded.comments(record.comments) {
            if item.comments.len() >= EMBED_LIMIT {
                break;
            }
            let Some(commenter) = current_user(state, &mut users, comment.author) else {
                continue;
            };
            item.comments
                .push(packed_comment_response(pack, &comment, commenter));
        }
        response.items.push(item);
    }
    crate::phase::MEMORIES_PACK.record(std::time::Duration::ZERO);
    Some(response)
}

/// Both serializers use the same current-state and cursor checks before reading immutable records.
fn unchanged_page(
    loaded: &Loaded,
    state: &crate::state::OwnerState,
    user_id: &str,
    start: NaiveDate,
    end: NaiveDate,
    before_at: Option<DateTime<Utc>>,
    before_id: &str,
) -> Option<(u128, Vec<usize>)> {
    if state.changed_in_run(user_id) && state.run_dates_overlap(start, end) {
        return None;
    }
    let author_id = uuid_value(user_id)?;
    let before = match before_at {
        Some(at) => Some((at.timestamp_micros(), uuid_value(before_id)?)),
        None => None,
    };
    let page = loaded.select(author_id, start, end, before);
    if state.any_gone_post_id(page.iter().map(|index| loaded.post_record(*index).id)) {
        crate::phase::MEMORIES_PACK_FALLBACK.record(std::time::Duration::ZERO);
        return None;
    }
    Some((author_id, page))
}

/// L02a：export の対象の投稿（作者の削除されていない投稿、(posted_at, id) の昇順）を pack で作る。
/// export は全期間なので、走行中に投稿の作成・削除があった作者（`changed_in_run`）は使わない。
/// 走行中に読み直された投稿（`gone_posts`）を含むときも None で、呼び出し側は SQL 版で答える
pub fn export_posts(user_id: &str) -> Option<Vec<Post>> {
    let loaded = loaded()?;
    let state = crate::state::owner()?;
    if state.changed_in_run(user_id) {
        return None;
    }
    let records = loaded.author_posts(uuid_value(user_id)?);
    if state.any_gone_post_id(records.clone().map(|post| post.id)) {
        crate::phase::EXPORT_PACK_FALLBACK.record(std::time::Duration::ZERO);
        return None;
    }
    crate::phase::EXPORT_PACK.record(std::time::Duration::ZERO);
    Some(
        records
            .map(|record| loaded.post(&record, user_id))
            .collect(),
    )
}

/// 前段で、Memories の要求の期間を URI から読む（`/api/memories?month=YYYY-MM`・`/api/memories/YYYY-MM-DD`）。
/// 読めなければ None（そのまま中継し、asia2 が 400 などを返す）
pub fn period_of(path: &str, query: Option<&str>) -> Option<(NaiveDate, NaiveDate)> {
    if path == "/api/memories" {
        let month = query?
            .split('&')
            .find_map(|pair| pair.strip_prefix("month="))?;
        let start = crate::timefmt::parse_year_month(month)?;
        return Some((start, start.checked_add_months(chrono::Months::new(1))?));
    }
    let date = path.strip_prefix("/api/memories/")?;
    let start = crate::timefmt::parse_date_only(date)?;
    Some((start, start.succ_opt()?))
}

#[cfg(test)]
mod interaction_tests;

#[cfg(test)]
mod mapped_tests;

#[cfg(test)]
mod tests;
