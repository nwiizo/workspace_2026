//! 検証済みの ISUHIST1 の固定長記録を、整列済み Rust 構造体へ複製せず読む。
//! 各読み出しはスタック上の値になる。既存の書き手・全件検証と同じ復号処理を使う。
use std::ops::Range;
use std::sync::Arc;

use anyhow::ensure;

use super::{
    AUTHOR_SIZE, COMMENT_SIZE, CommentRecord, HistoryPack, In, MAGIC, POST_SIZE, PostRecord,
    REALMOJI_SIZE, RealmojiRecord,
};

impl PostRecord {
    pub(super) fn read(input: &mut In<'_>) -> anyhow::Result<Self> {
        Ok(Self {
            id: input.u128()?,
            window: input.u128()?,
            image: input.u128()?,
            posted_at: input.i64()?,
            on_time_deadline: input.i64()?,
            date: input.i32()?,
            visibility: input.u16()?,
            location_kind: input.u16()?,
            latitude: input.f64()?,
            longitude: input.f64()?,
            locality: input.str_ref()?,
            caption: input.str_ref()?,
            realmojis: input.span()?,
            comments: input.span()?,
        })
    }
}

impl RealmojiRecord {
    pub(super) fn read(input: &mut In<'_>) -> anyhow::Result<Self> {
        Ok(Self {
            id: input.u128()?,
            image: input.u128()?,
            reactor: input.u128()?,
            created_at: input.i64()?,
            reaction_type: input.u16()?,
        })
    }
}

impl CommentRecord {
    pub(super) fn read(input: &mut In<'_>) -> anyhow::Result<Self> {
        Ok(Self {
            id: input.u128()?,
            author: input.u128()?,
            created_at: input.i64()?,
            body: input.str_ref()?,
        })
    }
}

pub(super) struct MappedRecords {
    // 同じ read_mapped の写像を共有し、別 open によるファイル差し替えとの競合を避ける。
    map: Arc<crate::image_pack::Mapping>,
    posts: Range<usize>,
    realmojis: Range<usize>,
    comments: Range<usize>,
}

fn table(input: &mut In<'_>, file_len: usize, size: usize) -> anyhow::Result<Range<usize>> {
    let count = input.count(size)?;
    let start = file_len - input.data.len();
    let len = count
        .checked_mul(size)
        .ok_or_else(|| anyhow::anyhow!("history table size"))?;
    input.take(len)?;
    Ok(start..start + len)
}

impl MappedRecords {
    /// HistoryPack::read_mapped の全件検証が済んだ、同じファイルの範囲だけを保持する。
    pub(super) fn new(pack: &HistoryPack) -> anyhow::Result<Self> {
        let map = Arc::clone(
            &pack
                .mapped
                .as_ref()
                .expect("read_mapped supplies a mapping")
                .map,
        );
        let data = map.as_slice();
        let mut input = In { data };
        ensure!(input.take(8)? == MAGIC, "not a history pack");
        for _ in 0..input.count(8)? {
            table(&mut input, data.len(), 1)?;
        }
        table(&mut input, data.len(), 1)?; // strings
        table(&mut input, data.len(), AUTHOR_SIZE)?;
        let posts = table(&mut input, data.len(), POST_SIZE)?;
        let realmojis = table(&mut input, data.len(), REALMOJI_SIZE)?;
        let comments = table(&mut input, data.len(), COMMENT_SIZE)?;
        ensure!(
            input.take(8)? == MAGIC && input.data.is_empty(),
            "history pack trailer"
        );
        Ok(Self {
            map,
            posts,
            realmojis,
            comments,
        })
    }

    pub(super) fn counts(&self) -> (usize, usize, usize) {
        (
            self.posts.len() / POST_SIZE,
            self.realmojis.len() / REALMOJI_SIZE,
            self.comments.len() / COMMENT_SIZE,
        )
    }

    fn input(&self, table: &Range<usize>, index: usize, size: usize) -> In<'_> {
        // 範囲は同じ写像から検証済み。slice の境界検査も残し、非整列の参照は作らない。
        let data = &self.map.as_slice()[table.clone()];
        In {
            data: &data[index * size..][..size],
        }
    }

    pub(super) fn post(&self, index: usize) -> PostRecord {
        PostRecord::read(&mut self.input(&self.posts, index, POST_SIZE))
            .expect("validated post record")
    }

    pub(super) fn realmoji(&self, index: usize) -> RealmojiRecord {
        RealmojiRecord::read(&mut self.input(&self.realmojis, index, REALMOJI_SIZE))
            .expect("validated reaction record")
    }

    pub(super) fn comment(&self, index: usize) -> CommentRecord {
        CommentRecord::read(&mut self.input(&self.comments, index, COMMENT_SIZE))
            .expect("validated comment record")
    }
}
