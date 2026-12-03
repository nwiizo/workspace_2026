//! 案 8（main-code-review-2330、implementer-claude）：asia1 が新しく計算した・受け取った画像の署名を、asia2 のアプリ
//! （asia の Memories の中継先）へ背景でまとめて送り、向こうの署名のキャッシュを温める。
//!
//! asia2 のアプリは中継された Memories の投稿・RealMoji・プロフィールの画像の URL を署名する。走行中の画像は事前計算の
//! 表に無く、asia2 のキャッシュも空から始まるので、SHA-NI の無い Nice 10 のプロセスで HMAC×1000 を計算していた
//! （E895 の最終日の 10 秒で 2,716 回・壁時計 4.8 秒＝アプリの CPU の大半）。同じ（鍵, 画像, exp）は asia1 が
//! 投稿・RealMoji・プロフィールの応答で計算済み（exp の刻みは 12 時間）。
//!
//! `ISUREAL_SIGN_PRIME_TO`（例 192.168.4.10:9091、asia2 のアプリの `ISUREAL_JPEG_SERVE`）を設定したプロセスだけが送る。
//! 送るのは計算済みの決定的な値だけで、送れなければ捨てる（向こうは従来どおり自前で計算する）。応答・認可は変わらない。
use std::io::Write as _;
use std::net::{SocketAddr, TcpStream};
use std::sync::LazyLock;
use std::sync::mpsc::{Receiver, SyncSender, sync_channel};
use std::time::{Duration, Instant};

/// 受け手（jpeg.rs の検証サービス）が見る印。長さの欄の第 30 ビット（本体の長さは 32MiB 未満なので重ならない）
pub(crate) const PRIME_FLAG: u32 = 0x4000_0000;
/// 1 回にまとめる件数の上限（受け手もこれを超える要求は閉じる）
pub(crate) const BATCH_LIMIT: usize = 256;
const BATCH_WAIT: Duration = Duration::from_millis(20);
const QUEUE_LIMIT: usize = 8192;
const CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
const WRITE_TIMEOUT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Entry {
    pub(crate) key: Vec<u8>,
    pub(crate) image_id: String,
    pub(crate) exp: i64,
    pub(crate) signature: [u8; 32],
}

static SENDER: LazyLock<Option<SyncSender<Entry>>> = LazyLock::new(|| {
    let addr: SocketAddr = std::env::var("ISUREAL_SIGN_PRIME_TO").ok()?.parse().ok()?;
    let (sender, receiver) = sync_channel(QUEUE_LIMIT);
    std::thread::Builder::new()
        .name("isureal-sign-prime".into())
        .spawn(move || run(addr, receiver))
        .ok()?;
    Some(sender)
});

/// 計算済みの署名を送る列に入れる（設定が無い・列が埋まっている・長すぎる値は入れない）
pub(crate) fn offer(key: &[u8], image_id: &str, exp: i64, signature: [u8; 32]) {
    let Some(sender) = SENDER.as_ref() else {
        return;
    };
    if key.len() > usize::from(u8::MAX) || image_id.len() > usize::from(u8::MAX) {
        return;
    }
    let entry = Entry {
        key: key.to_vec(),
        image_id: image_id.to_owned(),
        exp,
        signature,
    };
    if sender.try_send(entry).is_err() {
        crate::phase::SIGN_PRIME_DROPPED.record(Duration::ZERO);
    }
}

/// 長さの欄（印＋件数）と、件ごとに「鍵の長さ u8・鍵・ID の長さ u8・ID・exp i64・署名 32 bytes」（数値は big endian）
pub(crate) fn encode(batch: &[Entry]) -> Vec<u8> {
    let count = batch.len().min(BATCH_LIMIT);
    let mut frame = Vec::with_capacity(4 + count * 112);
    frame.extend_from_slice(&(PRIME_FLAG | count as u32).to_be_bytes());
    for entry in &batch[..count] {
        frame.push(entry.key.len() as u8);
        frame.extend_from_slice(&entry.key);
        frame.push(entry.image_id.len() as u8);
        frame.extend_from_slice(entry.image_id.as_bytes());
        frame.extend_from_slice(&entry.exp.to_be_bytes());
        frame.extend_from_slice(&entry.signature);
    }
    frame
}

fn run(addr: SocketAddr, receiver: Receiver<Entry>) {
    let mut stream: Option<TcpStream> = None;
    while let Ok(first) = receiver.recv() {
        let deadline = Instant::now() + BATCH_WAIT;
        let mut batch = vec![first];
        while batch.len() < BATCH_LIMIT {
            match receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                Ok(entry) => batch.push(entry),
                Err(_) => break,
            }
        }
        let frame = encode(&batch);
        let sent = (|| -> std::io::Result<()> {
            if stream.is_none() {
                let connected = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
                connected.set_nodelay(true)?;
                connected.set_write_timeout(Some(WRITE_TIMEOUT))?;
                stream = Some(connected);
            }
            stream.as_mut().expect("connected above").write_all(&frame)
        })();
        let phase = if sent.is_ok() {
            &crate::phase::SIGN_PRIME_SENT
        } else {
            // 次のまとまりで張り直す。この分は捨てる（受け手は自前で計算する）
            stream = None;
            &crate::phase::SIGN_PRIME_DROPPED
        };
        for _ in &batch {
            phase.record(Duration::ZERO);
        }
    }
}
