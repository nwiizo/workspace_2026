//! 複製が持ち主へ送る受け取り確認（ACK）の帳簿。
//!
//! 従来は 1 本ずつ送り、送信中に当てた位置は前の ACK の往復（WAN 100〜230ms）が終わるまで送れなかった。
//! 持ち主の `acknowledge` は複製ごとに最大の位置だけを残すので、何本か同時に送っても、古い ACK が後から
//! 届いても、持ち主の記録は下がらない。ここでは同時に送る本数（`limit`）・最後に送り出した位置・
//! 届いた最大の位置だけを持つ。`limit` が 1 なら従来と同じ動き。
use super::Cursor;

#[derive(Default)]
pub(super) struct AckBook {
    /// 持ち主に届いた最大の位置（同じ世代の中で。世代が違えば後から届いた方）
    acked: Option<Cursor>,
    /// 最後に送り出した位置（送信中か、届いたか）。失敗したら外し、次の batch で送り直す（N2）
    sent: Option<Cursor>,
    inflight: usize,
}

impl AckBook {
    /// 当てた位置をまだ持ち主が受けていなければ true
    pub(super) fn pending(&self, applied: &Cursor) -> bool {
        self.acked.as_ref() != Some(applied)
    }

    /// 送るなら枠を 1 つ取って true。枠が埋まっている・同じ位置を送り出し済みなら false
    pub(super) fn begin(&mut self, cursor: &Cursor, limit: usize) -> bool {
        if self.inflight >= limit.max(1) || self.sent.as_ref() == Some(cursor) {
            return false;
        }
        self.inflight += 1;
        self.sent = Some(cursor.clone());
        true
    }

    /// 送った ACK の結果。成功なら届いた位置を進め（下げない）、失敗なら送り直せるようにする
    pub(super) fn finish(&mut self, cursor: Cursor, delivered: bool) {
        self.inflight = self.inflight.saturating_sub(1);
        if delivered {
            let newer = self
                .acked
                .as_ref()
                .is_none_or(|acked| acked.epoch != cursor.epoch || cursor.seq > acked.seq);
            if newer {
                self.acked = Some(cursor);
            }
        } else if self.sent.as_ref() == Some(&cursor) {
            self.sent = None;
        }
    }
}

#[cfg(test)]
mod tests;
