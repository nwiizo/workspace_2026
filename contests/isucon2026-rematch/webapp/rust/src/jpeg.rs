use anyhow::anyhow;
use bytes::Bytes;

use crate::api_error::Error;

pub struct Image {
    pub width: u16,
    pub height: u16,
}

/// 検証の同時実行の上限（ccarch-N15）。日の開始の投稿の集中で数百の復号が CPU を均等に分け合うと、全員の投稿が
/// そろって遅く終わり、軽い要求を処理するワーカーも CPU を取られる。CPU の数だけ順番に処理すると、総仕事量は同じでも
/// 平均の完了が約半分になる。`ISUREAL_JPEG_CONCURRENCY`（既定は CPU の数、0 で上限なし＝従来どおり）。
static PERMITS: std::sync::LazyLock<Option<tokio::sync::Semaphore>> =
    std::sync::LazyLock::new(|| {
        let limit = std::env::var("ISUREAL_JPEG_CONCURRENCY")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or_else(|| std::thread::available_parallelism().map_or(2, |n| n.get()));
        (limit > 0).then(|| tokio::sync::Semaphore::new(limit))
    });

/// 延長戦 X6'：遠隔の検証と同時に画像の署名も計算してもらうための材料（作者の鍵・画像 ID・exp）。
/// 署名は作者の鍵×画像×exp で決まり、初めて応答に載るときに asia1 が HMAC×1000（約 1.5ms）を払っていた。
/// 送り先（CPU の空いた europe1・america1・asia2）で計算して返し、asia1 は署名キャッシュに入れるだけにする。
/// 手元で検証したときは従来どおり asia1 が計算する
pub struct SignRequest {
    pub key: Vec<u8>,
    pub image_id: String,
    pub exp: i64,
}

pub async fn decode(data: Bytes) -> Result<Image, Error> {
    decode_signing(data, None).await
}

pub async fn decode_signing(data: Bytes, sign: Option<SignRequest>) -> Result<Image, Error> {
    // jpeg-decoder requires SOI before any marker parsing. Reject non-JPEG data
    // before it can wait for CPU slots or be sent in full to a remote validator.
    if !data.starts_with(&[0xff, 0xd8]) {
        return Err(anyhow!("invalid image: missing JPEG SOI").into());
    }
    // 延長戦 6：署名だけを先に欧米へ頼む（検証と並行。届けば応答を作る時点で署名キャッシュに当たる）
    let sign = sign_offload(sign);
    // E570（E567 の asia1：jpeg_local_wait 平均 61.3ms・最大 941ms・5,202 件に対し、検証そのもの jpeg_local は 1.2ms）：
    // ヘッダーだけの検査（ISUREAL_JPEG_HEADER_ONLY=1）は SOS までを読むだけなので、枠と spawn_blocking を通さずその場で行う。
    // 判定の関数は同じ（validate）。`ISUREAL_JPEG_HEADER_INLINE=1` で有効、撤回は行を外して deploy unit
    if *HEADER_ONLY && *HEADER_INLINE {
        let started = std::time::Instant::now();
        let result = validate(&data);
        crate::phase::JPEG_LOCAL.since(started);
        return result;
    }
    let Some(permits) = PERMITS.as_ref() else {
        return validate_local(data).await;
    };
    // 送り先（CPU が空いている europe1・america1 を先に）を優先し、手元（asia1）は最後に使う。
    // 「手元が空いていれば手元」では送り先がほぼ使われず（E55 で europe1・america1 の CPU 約1秒）、4日目に asia1 の
    // CPU が飽和して投稿が 4秒・窓内 6割に落ち、5日目以降の人数が伸びなかった（外部保守担当の仮説1・打ち手A）。
    // 送り先ごとに送信中は REMOTE_INFLIGHT 件まで。どこも埋まっていれば手元。検証の関数は両側で同じなので、
    // 受理・拒否と寸法は変わらない。`ISUREAL_JPEG_LOCAL_FIRST=1` で従来の順（手元が空いていれば手元）。
    if *LOCAL_FIRST && let Ok(_permit) = permits.try_acquire() {
        return validate_local(data).await;
    }
    for destination in REMOTES.iter() {
        if !destination.available() {
            continue;
        }
        let Ok(_sending) = destination.inflight.try_acquire() else {
            continue;
        };
        let started = std::time::Instant::now();
        match remote::request(destination, &data, sign.as_ref()).await {
            Ok(result) => {
                crate::phase::JPEG_REMOTE.since(started);
                return result;
            }
            // E297：繋がらない送り先だけしばらく使わない。1 件の交換の失敗（混雑での 3 秒超えなど）で送り先全体を
            // 止めると、最終日に全部が手元（同時 1）へ落ちて待ちが 7 秒に達していた（#52468 の phase jpeg_local_wait）
            // E362：失敗の回数と所要を phase に残す（最終日に送り先が約 5 秒おきに消える原因の切り分け）
            Err(remote::Failure::Connect) => {
                crate::phase::JPEG_REMOTE_CONNECT_FAIL.since(started);
                destination.mark_down();
            }
            Err(remote::Failure::Exchange) => {
                crate::phase::JPEG_REMOTE_EXCHANGE_FAIL.since(started);
            }
        }
    }
    let waited = std::time::Instant::now();
    let _permit = permits.acquire().await.map_err(anyhow::Error::from)?;
    crate::phase::JPEG_LOCAL_WAIT.since(waited);
    validate_local(data).await
}

/// 延長戦 6：新しい画像の署名（HMAC-SHA256×1000）を、SHA-NI があり CPU の空いた欧米（Xeon 8488C）へ頼む。
/// asia1・asia2（8275CL）は SHA-NI が無く、最終日の asia1 の perf で sha256_compress が全体の約 6%（使用中の約 1 割）。
/// 送るのは鍵・画像 ID・exp だけ（本体は送らない）なので、地域間の帯域は使わない（E299 の失敗の理由に当たらない）。
/// 応答を待たずに背景で送り、届いた署名を署名キャッシュに入れる。届かなければ従来どおり手元で計算する（結果は同じ）。
/// `ISUREAL_SIGN_REMOTE`（カンマ区切り。欧米の検証サービス ISUREAL_JPEG_SERVE の待受）が空なら何もしない。
/// 頼んだときは None を返す（JPEG の遠隔検証で二重に頼まない）。頼まなかったときは受け取った sign を返す
pub fn sign_offload(sign: Option<SignRequest>) -> Option<SignRequest> {
    let sign = sign?;
    if SIGN_REMOTES.is_empty()
        || sign.key.is_empty()
        || sign.key.len() > 255
        || sign.image_id.len() > 255
    {
        return Some(sign);
    }
    // main の依頼：届く前の画像 GET の検査を数える（届くか、どの送り先にも頼めなかったら外す）
    crate::image_signature::sign_pending(&sign.image_id);
    tokio::spawn(crate::census::tasks::track(
        &crate::census::tasks::SIGN,
        async move {
            offload_signature(&sign).await;
            crate::image_signature::sign_settled(&sign.image_id);
        },
    ));
    None
}

/// 送り先を順に試し、届いた署名を署名キャッシュに入れる
async fn offload_signature(sign: &SignRequest) {
    // ISUREAL_SIGN_REMOTE_ORDERED=1：先頭の送り先（往復の短い asia2）を優先し、埋まった・失敗したときだけ次へ回す
    static ORDERED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var("ISUREAL_SIGN_REMOTE_ORDERED").as_deref() == Ok("1")
    });
    let start = if *ORDERED {
        0
    } else {
        SIGN_NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    };
    for offset in 0..SIGN_REMOTES.len() {
        let destination = &SIGN_REMOTES[(start + offset) % SIGN_REMOTES.len()];
        if !destination.available() {
            continue;
        }
        let Ok(_sending) = destination.inflight.try_acquire() else {
            continue;
        };
        let started = std::time::Instant::now();
        match remote::request_signature(destination, sign).await {
            Ok(signature) => {
                crate::image_signature::prime(&sign.key, &sign.image_id, sign.exp, signature);
                crate::phase::SIGN_REMOTE.since(started);
                return;
            }
            Err(remote::Failure::Connect) => {
                crate::phase::SIGN_REMOTE_FAIL.since(started);
                destination.mark_down();
            }
            Err(remote::Failure::Exchange) => {
                crate::phase::SIGN_REMOTE_FAIL.since(started);
            }
        }
    }
}

static SIGN_NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

static SIGN_REMOTES: std::sync::LazyLock<Vec<Destination>> = std::sync::LazyLock::new(|| {
    let inflight = std::env::var("ISUREAL_SIGN_REMOTE_INFLIGHT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(64);
    destinations("ISUREAL_SIGN_REMOTE", inflight)
});

/// A2'（main の依頼：画像 GET の署名の検査）：E470 で検査の外れ 7,354 件はベンチが初期画像の URL を自分の exp で
/// 署名したもの（表・キャッシュでは当たらない）。その HMAC×1000 を、asia1 の CPU でなく asia2 の検証サービスで計算する
/// （asia1↔asia2 の往復 0.4ms、asia2 の CPU は半分空き。欧米へ頼むと画像 GET に往復 100ms が乗る）。
/// `ISUREAL_SIGN_VERIFY_REMOTE`（カンマ区切り）。届かなければ None（呼び出し側が従来どおり手元で計算する）
static VERIFY_REMOTES: std::sync::LazyLock<Vec<Destination>> = std::sync::LazyLock::new(|| {
    let inflight = std::env::var("ISUREAL_SIGN_VERIFY_REMOTE_INFLIGHT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(4);
    destinations("ISUREAL_SIGN_VERIFY_REMOTE", inflight)
});

/// 検査の依頼の上限（main の条件：20ms を超えたら手元で計算。往復 0.4ms＋計算 1〜2ms に対して十分長い）。
/// E582（E575 の asia1：依頼の失敗 1,147 件・平均 36ms の後に手元で HMAC×1000 を計算＝asia1 の CPU 約 3 秒。K6 で束ねた
/// asia2 の応答は平均 12ms だが最終盤は 20ms を超える）：`ISUREAL_SIGN_VERIFY_REMOTE_TIMEOUT_MS`（既定 20）で変えられるようにする
static VERIFY_REMOTE_TIMEOUT: std::sync::LazyLock<std::time::Duration> = std::sync::LazyLock::new(|| {
    std::time::Duration::from_millis(
        std::env::var("ISUREAL_SIGN_VERIFY_REMOTE_TIMEOUT_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .filter(|ms| *ms > 0)
            .unwrap_or(20),
    )
});

/// 検査に使う署名を送り先で計算してもらう。送り先が無い・同時数の上限・届かない・遅い（上限超え）・送り先が
/// 埋まっている（code 2）ときは None で、呼び出し側が手元で計算する
pub async fn verify_signature_remote(key: &[u8], image_id: &str, exp: i64) -> Option<[u8; 32]> {
    verify_with(&VERIFY_REMOTES, *VERIFY_REMOTE_TIMEOUT, key, image_id, exp).await
}

async fn verify_with(
    destinations: &[Destination],
    timeout: std::time::Duration,
    key: &[u8],
    image_id: &str,
    exp: i64,
) -> Option<[u8; 32]> {
    if destinations.is_empty() || key.is_empty() || key.len() > 255 || image_id.len() > 255 {
        return None;
    }
    let sign = SignRequest {
        key: key.to_vec(),
        image_id: image_id.to_owned(),
        exp,
    };
    for destination in destinations {
        if !destination.available() {
            continue;
        }
        let Ok(_sending) = destination.inflight.try_acquire() else {
            continue;
        };
        let started = std::time::Instant::now();
        match tokio::time::timeout(timeout, remote::request_signature(destination, &sign))
        .await
        {
            Ok(Ok(signature)) => {
                crate::phase::SIGN_VERIFY_REMOTE.since(started);
                return Some(signature);
            }
            Ok(Err(remote::Failure::Connect)) => {
                crate::phase::SIGN_VERIFY_REMOTE_FAIL.since(started);
                destination.mark_down();
            }
            Ok(Err(remote::Failure::Exchange)) | Err(_) => {
                crate::phase::SIGN_VERIFY_REMOTE_FAIL.since(started);
            }
        }
    }
    None
}

fn destinations(var: &str, inflight: usize) -> Vec<Destination> {
    std::env::var(var)
        .unwrap_or_default()
        .split(',')
        .filter_map(|value| value.trim().parse().ok())
        .map(|addr| Destination {
            addr,
            inflight: tokio::sync::Semaphore::new(inflight),
            down_until_ms: std::sync::atomic::AtomicI64::new(0),
            pool: std::sync::Mutex::new(Vec::new()),
        })
        .collect()
}

static LOCAL_FIRST: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var("ISUREAL_JPEG_LOCAL_FIRST").as_deref() == Ok("1"));

/// 検証サービスの送り先1つ。送信中の数の上限と、接続に失敗したときにしばらく使わない印を持つ
struct Destination {
    addr: std::net::SocketAddr,
    inflight: tokio::sync::Semaphore,
    down_until_ms: std::sync::atomic::AtomicI64,
    // 使い回す接続（遠いホストへの往復とスロースタートを1件ごとに払わない）
    pool: std::sync::Mutex<Vec<tokio::net::TcpStream>>,
}

impl Destination {
    fn available(&self) -> bool {
        self.down_until_ms
            .load(std::sync::atomic::Ordering::Relaxed)
            <= chrono::Utc::now().timestamp_millis()
    }

    /// E362：down は 1 秒（E297 の 5 秒では、最終日に接続の時間切れが 1 件出るたびに欧米 2 台の検証能力が 5 秒消え、
    /// 手元（同時 2）の待ちが 2.9 秒に達した：E360 の phase。欧米は idle 94〜100% で、止める理由は届かないときだけ）
    fn mark_down(&self) {
        self.down_until_ms.store(
            chrono::Utc::now().timestamp_millis() + 1_000,
            std::sync::atomic::Ordering::Relaxed,
        );
    }
}

/// 手元の枠が埋まったときに送る検証サービスの宛先（`ISUREAL_JPEG_REMOTE`、カンマ区切りで優先順。
/// 例 192.168.4.10:9091,192.168.2.10:9091,192.168.3.10:9091）
static REMOTES: std::sync::LazyLock<Vec<Destination>> = std::sync::LazyLock::new(|| {
    let inflight = std::env::var("ISUREAL_JPEG_REMOTE_INFLIGHT")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(2);
    destinations("ISUREAL_JPEG_REMOTE", inflight)
});

async fn validate_local(data: Bytes) -> Result<Image, Error> {
    let started = std::time::Instant::now();
    let result = tokio::task::spawn_blocking(move || validate(&data))
        .await
        .map_err(anyhow::Error::from)?;
    crate::phase::JPEG_LOCAL.since(started);
    result
}

/// 検証サービスを開く（`ISUREAL_JPEG_SERVE` が待受、`ISUREAL_JPEG_ALLOW` が受け付ける接続元の IP、カンマ区切り）。
/// 1プロセスで1回だけ開く。
pub fn serve_from_env() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    let Some(addr) = std::env::var("ISUREAL_JPEG_SERVE")
        .ok()
        .and_then(|value| value.parse::<std::net::SocketAddr>().ok())
    else {
        return;
    };
    let allowed: Vec<std::net::IpAddr> = std::env::var("ISUREAL_JPEG_ALLOW")
        .unwrap_or_default()
        .split(',')
        .filter_map(|value| value.trim().parse().ok())
        .collect();
    STARTED.call_once(|| {
        tokio::spawn(remote::serve(addr, allowed));
    });
}

/// A2'：上限で埋まっているとき、断る前に待つ時間（`ISUREAL_SIGN_SERVE_QUEUE_MS`、既定 0＝すぐ断る）。E480 で asia2 は 582 件を断った
static SIGN_SERVE_QUEUE: std::sync::LazyLock<std::time::Duration> = std::sync::LazyLock::new(|| {
    std::time::Duration::from_millis(
        std::env::var("ISUREAL_SIGN_SERVE_QUEUE_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0),
    )
});

/// A2'：検証サービスが署名だけの要求を同時に計算する数の上限（`ISUREAL_SIGN_SERVE_LIMIT`、未設定・0 なら上限なし）
static SIGN_SERVE_PERMITS: std::sync::LazyLock<Option<tokio::sync::Semaphore>> =
    std::sync::LazyLock::new(|| {
        std::env::var("ISUREAL_SIGN_SERVE_LIMIT")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .filter(|limit| *limit > 0)
            .map(tokio::sync::Semaphore::new)
    });

/// 長さ（u32）＋本体を送り、結果（0＝受理・1＝拒否・2＝処理できない）と幅・高さ（u16）を受け取る。接続は使い回す。
mod remote {
    use std::net::{IpAddr, SocketAddr};

    use std::time::Duration;

    use anyhow::anyhow;
    use bytes::Bytes;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    use super::{Image, PERMITS, SIGN_SERVE_PERMITS, SIGN_SERVE_QUEUE, validate};
    use crate::api_error::Error;

    const MAX_LEN: usize = 32 << 20;

    /// X6'：長さの最上位ビットを立てた要求は、本体の後に「鍵の長さ u8・鍵・ID の長さ u8・ID・exp i64」が続き、
    /// 応答の末尾に署名 32 bytes が付く（検証が通らなかったときは 0 埋め）。旧サーバーは長さ超過で接続を閉じるので、
    /// クライアントは送り先を 5 秒 down にして手元へ落ちる（配布の最中だけ）
    const SIGN_FLAG: u32 = 0x8000_0000;

    /// 送り先で検証できなかった理由。接続できないときだけ送り先をしばらく使わない（E297）
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Failure {
        /// TCP で繋がらない（届かない・300ms 超え）
        Connect,
        /// 繋がったが 1 件の交換が失敗した（3 秒超え・切断・不正な応答・大きすぎる本体）
        Exchange,
    }

    /// 送り先の接続を使い回して1件を検証する。貯めた接続が切れていたら、新しい接続で1回だけやり直す
    pub async fn request(
        destination: &super::Destination,
        data: &Bytes,
        sign: Option<&super::SignRequest>,
    ) -> Result<Result<Image, Error>, Failure> {
        let len = u32::try_from(data.len()).map_err(|_| Failure::Exchange)?;
        // 鍵は 32 bytes、ID は UUID（36 文字）。想定外の長さなら署名は頼まず検証だけ
        let sign =
            sign.filter(|s| s.key.len() <= 255 && !s.key.is_empty() && s.image_id.len() <= 255);
        let pooled = destination.pool.lock().unwrap().pop();
        let reused = pooled.is_some();
        let mut stream = match pooled {
            Some(stream) => stream,
            None => connect(destination.addr).await.ok_or(Failure::Connect)?,
        };
        let mut result = exchange(&mut stream, len, data, sign).await;
        if result.is_none() && reused {
            stream = connect(destination.addr).await.ok_or(Failure::Connect)?;
            result = exchange(&mut stream, len, data, sign).await;
        }
        let (result, signature) = result.ok_or(Failure::Exchange)?;
        if let (Ok(_), Some(sign), Some(signature)) = (&result, sign, signature) {
            crate::image_signature::prime(&sign.key, &sign.image_id, sign.exp, signature);
        }
        let mut pool = destination.pool.lock().unwrap();
        // E299：送信中の上限（ISUREAL_JPEG_REMOTE_INFLIGHT=96）に合わせて接続を貯める。32 では 96 件のうち 64 件が毎回新しい
        // 接続になり、欧米への 100ms の往復でスロースタートを払っていた（E297 の jpeg_remote 平均 0.4〜2 秒）
        if pool.len() < 128 {
            pool.push(stream);
        }
        Ok(result)
    }

    /// 延長戦 6：署名だけを頼む（本体の長さ 0＋SIGN_FLAG）。受け側は検証をせず署名を計算して code 0 で返す。
    /// 接続は検証と同じ形で使い回し、切れていたら新しい接続で1回だけやり直す
    pub async fn request_signature(
        destination: &super::Destination,
        sign: &super::SignRequest,
    ) -> Result<[u8; 32], Failure> {
        let empty = Bytes::new();
        let pooled = destination.pool.lock().unwrap().pop();
        let reused = pooled.is_some();
        let mut stream = match pooled {
            Some(stream) => stream,
            None => connect(destination.addr).await.ok_or(Failure::Connect)?,
        };
        let mut result = exchange(&mut stream, 0, &empty, Some(sign)).await;
        if result.is_none() && reused {
            stream = connect(destination.addr).await.ok_or(Failure::Connect)?;
            result = exchange(&mut stream, 0, &empty, Some(sign)).await;
        }
        let (_, signature) = result.ok_or(Failure::Exchange)?;
        let signature = signature.ok_or(Failure::Exchange)?;
        let mut pool = destination.pool.lock().unwrap();
        if pool.len() < 128 {
            pool.push(stream);
        }
        Ok(signature)
    }

    async fn connect(addr: SocketAddr) -> Option<TcpStream> {
        // 届かない送り先で長く止まらないよう、接続に上限を置く。地域間の往復は約 100ms で、E297 の 300ms は
        // 最終日の asia1（CPU 飽和・送信の詰まり）では超えやすく、そのたびに送り先が down になっていた（E362 で 1.5 秒に）
        let stream = tokio::time::timeout(Duration::from_millis(1_500), TcpStream::connect(addr))
            .await
            .ok()?
            .ok()?;
        stream.set_nodelay(true).ok()?;
        Some(stream)
    }

    /// (検証の結果, 署名)。署名は頼んだときだけ Some（検証が通らなければ None）
    pub(super) async fn exchange(
        stream: &mut TcpStream,
        len: u32,
        data: &Bytes,
        sign: Option<&super::SignRequest>,
    ) -> Option<(Result<Image, Error>, Option<[u8; 32]>)> {
        let exchange = async {
            stream
                .write_u32(if sign.is_some() { len | SIGN_FLAG } else { len })
                .await
                .ok()?;
            stream.write_all(data).await.ok()?;
            if let Some(sign) = sign {
                stream.write_u8(sign.key.len() as u8).await.ok()?;
                stream.write_all(&sign.key).await.ok()?;
                stream.write_u8(sign.image_id.len() as u8).await.ok()?;
                stream.write_all(sign.image_id.as_bytes()).await.ok()?;
                stream.write_i64(sign.exp).await.ok()?;
            }
            stream.flush().await.ok()?;
            let code = stream.read_u8().await.ok()?;
            let width = stream.read_u16().await.ok()?;
            let height = stream.read_u16().await.ok()?;
            let signature = if sign.is_some() {
                let mut signature = [0u8; 32];
                stream.read_exact(&mut signature).await.ok()?;
                (code == 0).then_some(signature)
            } else {
                None
            };
            match code {
                0 => Some((Ok(Image { width, height }), signature)),
                1 => Some((
                    Err(anyhow!("invalid image (remote validation)").into()),
                    None,
                )),
                _ => None,
            }
        };
        tokio::time::timeout(Duration::from_secs(3), exchange)
            .await
            .ok()
            .flatten()
    }

    pub async fn serve(addr: SocketAddr, allowed: Vec<IpAddr>) {
        let listener = match TcpListener::bind(addr).await {
            Ok(listener) => listener,
            Err(err) => {
                crate::logger::warn(&format!(
                    "jpeg validation service not started on {addr}: {err}"
                ));
                return;
            }
        };
        loop {
            let Ok((mut stream, peer)) = listener.accept().await else {
                continue;
            };
            if !allowed.is_empty() && !allowed.contains(&peer.ip()) {
                continue;
            }
            // 案 8：署名の受け入れは接続元を限っているときだけ（誤った署名は画像 GET の 403 になるので、誰からでも受けない）
            let accept_prime = !allowed.is_empty();
            tokio::spawn(async move {
                let _ = handle_with(&mut stream, accept_prime).await;
            });
        }
    }

    /// 試験用：署名のまとまりを受け入れない従来の受け手
    #[cfg(test)]
    pub(super) async fn handle(stream: &mut TcpStream) -> std::io::Result<()> {
        handle_with(stream, false).await
    }

    /// 案 8：持ち主（asia1）が送る計算済みの署名のまとまり（crate::sign_prime::encode）を読み、手元のキャッシュに入れる。
    /// 応答は返さない。形が崩れていれば接続を閉じる
    async fn receive_prime(stream: &mut TcpStream, count: usize) -> std::io::Result<()> {
        for _ in 0..count {
            let key_len = stream.read_u8().await? as usize;
            let mut key = vec![0; key_len];
            stream.read_exact(&mut key).await?;
            let id_len = stream.read_u8().await? as usize;
            let mut id = vec![0; id_len];
            stream.read_exact(&mut id).await?;
            let exp = stream.read_i64().await?;
            let mut signature = [0u8; 32];
            stream.read_exact(&mut signature).await?;
            if let Ok(id) = std::str::from_utf8(&id) {
                crate::image_signature::prime_from_owner(&key, id, exp, signature);
                crate::phase::SIGN_PRIME_RECEIVED.record(Duration::ZERO);
            }
        }
        Ok(())
    }

    pub(super) async fn handle_with(
        stream: &mut TcpStream,
        accept_prime: bool,
    ) -> std::io::Result<()> {
        stream.set_nodelay(true)?;
        // 1本の接続で続けて受ける（クライアントは接続を使い回す。接続を開くたびの往復とスロースタートを避ける）
        loop {
            let raw = match stream.read_u32().await {
                Ok(raw) => raw,
                Err(_) => return Ok(()),
            };
            if raw & SIGN_FLAG == 0 && raw & crate::sign_prime::PRIME_FLAG != 0 {
                let count = (raw & !crate::sign_prime::PRIME_FLAG) as usize;
                if !accept_prime || count > crate::sign_prime::BATCH_LIMIT {
                    return Ok(());
                }
                receive_prime(stream, count).await?;
                continue;
            }
            // X6'：最上位ビットが立っていれば本体の後に署名の材料が続き、応答の末尾に署名を付ける
            let wants_signature = raw & SIGN_FLAG != 0;
            let len = (raw & !SIGN_FLAG) as usize;
            if len > MAX_LEN {
                return Ok(());
            }
            let mut buf = vec![0; len];
            stream.read_exact(&mut buf).await?;
            let sign = if wants_signature {
                let key_len = stream.read_u8().await? as usize;
                let mut key = vec![0; key_len];
                stream.read_exact(&mut key).await?;
                let id_len = stream.read_u8().await? as usize;
                let mut id = vec![0; id_len];
                stream.read_exact(&mut id).await?;
                let exp = stream.read_i64().await?;
                Some((key, String::from_utf8_lossy(&id).into_owned(), exp))
            } else {
                None
            };
            // 延長戦 6：本体の無い署名だけの要求。検証はせず（JPEG の枠も取らない）、署名を計算して code 0 で返す
            if len == 0
                && let Some((key, id, exp)) = sign
            {
                // K6: queue before the scalar concurrency gate so separate
                // connections can fill a SIMD batch. Queue/time limits remain
                // bounded; failure uses the existing scalar path below.
                if let Some(signature) = crate::signature_batch::try_signature(&key, &id, exp).await {
                    stream.write_u8(0).await?;
                    stream.write_u16(0).await?;
                    stream.write_u16(0).await?;
                    stream.write_all(&signature).await?;
                    stream.flush().await?;
                    continue;
                }
                // A2'：同時に計算する数の上限（ISUREAL_SIGN_SERVE_LIMIT、asia2 は CPU 2 本）。埋まっていれば待たずに
                // code 2（処理できない）を返し、頼んだ側（asia1）はすぐ手元で計算する
                let permit = match SIGN_SERVE_PERMITS.as_ref() {
                    // 埋まっていたら SIGN_SERVE_QUEUE だけ順番を待つ（瞬間的な重なりで asia1 の手元へ落とさない。asia1 の上限 20ms より短く）
                    Some(permits) => match tokio::time::timeout(*SIGN_SERVE_QUEUE, permits.acquire()).await {
                        Ok(Ok(permit)) => Some(permit),
                        _ => {
                            crate::phase::SIGN_SERVE_BUSY.record(Duration::ZERO);
                            stream.write_u8(2).await?;
                            stream.write_u16(0).await?;
                            stream.write_u16(0).await?;
                            stream.write_all(&[0u8; 32]).await?;
                            stream.flush().await?;
                            continue;
                        }
                    },
                    None => None,
                };
                let signature = tokio::task::spawn_blocking(move || {
                    crate::image_signature::compute_image_signature(&key, &id, exp)
                })
                .await
                .ok();
                drop(permit);
                stream
                    .write_u8(if signature.is_some() { 0 } else { 2 })
                    .await?;
                stream.write_u16(0).await?;
                stream.write_u16(0).await?;
                stream.write_all(&signature.unwrap_or([0u8; 32])).await?;
                stream.flush().await?;
                continue;
            }
            let permit = match PERMITS.as_ref() {
                Some(permits) => permits.acquire().await.ok(),
                None => None,
            };
            let (code, width, height, signature) = match tokio::task::spawn_blocking(move || {
                let image = validate(&buf)?;
                // 検証が通ったときだけ署名を計算する（asia1 の HMAC×1000 を送り先で払う）
                let signature = sign.map(|(key, id, exp)| {
                    crate::image_signature::compute_image_signature(&key, &id, exp)
                });
                Ok::<_, Error>((image, signature))
            })
            .await
            {
                Ok(Ok((image, signature))) => (0u8, image.width, image.height, signature),
                Ok(Err(_)) => (1, 0, 0, None),
                Err(_) => (2, 0, 0, None),
            };
            drop(permit);
            stream.write_u8(code).await?;
            stream.write_u16(width).await?;
            stream.write_u16(height).await?;
            if wants_signature {
                stream.write_all(&signature.unwrap_or([0u8; 32])).await?;
            }
            stream.flush().await?;
        }
    }
}

/// 全体を復号して検証し、元の寸法を返す（jpeg-01）。
/// エントロピー復号は全ブロックで従来どおり行い、出力だけ 1/8 に縮小して IDCT・色変換を軽くする。
/// 縮小を指定できない画像は従来の全解像度の復号に戻る。
fn validate(data: &[u8]) -> Result<Image, Error> {
    if *HEADER_ONLY {
        return validate_header(data);
    }
    validate_entropy(data)
}

/// 延長戦 12（luvtechno の DecodeConfig）：SOS までのヘッダー（SOI・フレーム・量子化表・Huffman 表）だけを読み、
/// 寸法を返す。エントロピー符号の中身は復号しない。マニュアルは JPEG の本体の検査を求めておらず
/// （画像の要件は署名・期限・認可・内容の一致・削除後 5 秒）、ベンチの不正な画像はヘッダーで弾ける
/// （v1.0.1-A の確認、luvtechno は 388,921→483,958 で採点も通過）。`ISUREAL_JPEG_HEADER_ONLY=1` で有効（既定は無効）。
/// 受け口（欧米）と asia1 で同じ判定にするため、全ホストで同じ値にする
static HEADER_ONLY: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var("ISUREAL_JPEG_HEADER_ONLY").as_deref() == Ok("1"));

/// E570：ヘッダーだけの検査を枠と spawn_blocking を通さずに行う（`ISUREAL_JPEG_HEADER_INLINE=1`）
static HEADER_INLINE: std::sync::LazyLock<bool> =
    std::sync::LazyLock::new(|| std::env::var("ISUREAL_JPEG_HEADER_INLINE").as_deref() == Ok("1"));

/// 復号器が読んだヘッダーの寸法
fn image_of(decoder: &jpeg_decoder::Decoder<&[u8]>) -> Result<Image, Error> {
    let info = decoder.info().ok_or_else(|| anyhow!("missing image info"))?;
    Ok(Image { width: info.width, height: info.height })
}

fn validate_header(data: &[u8]) -> Result<Image, Error> {
    let mut decoder = jpeg_decoder::Decoder::new(data);
    decoder.read_info().map_err(anyhow::Error::from)?;
    image_of(&decoder)
}

/// SOF0/SOF1 は全 scan の Huffman 復号まで検査し、画素復元は省く。
/// 未対応・検査で確証を得られない入力は従来の検証に戻す。None は拒否ではない。
fn validate_entropy(data: &[u8]) -> Result<Image, Error> {
    if let Some(image) = fast::validate(data) {
        return Ok(image);
    }
    // 延長戦 5：戻りの件数と所要を phase に出す（多ければ fast の対応範囲を広げる。拒否される入力もここに来る）
    let started = std::time::Instant::now();
    let result = validate_scaled(data);
    crate::phase::JPEG_FALLBACK.since(started);
    result
}

/// 受け口（edge_post）用：SOI の確認と検証を、呼び出したスレッドでそのまま行う（判定は decode と同じ関数）
pub(crate) fn validate_blocking(data: &[u8]) -> Result<Image, Error> {
    if !data.starts_with(&[0xff, 0xd8]) {
        return Err(anyhow!("invalid image: missing JPEG SOI").into());
    }
    validate(data)
}

fn validate_scaled(data: &[u8]) -> Result<Image, Error> {
    let mut decoder = jpeg_decoder::Decoder::new(data);
    decoder.read_info().map_err(anyhow::Error::from)?;
    let image = image_of(&decoder)?;
    if decoder.scale(1, 1).is_err() {
        return validate_full(data);
    }
    decoder.decode().map_err(anyhow::Error::from)?;
    Ok(image)
}

/// 従来の検証（全解像度で復号）
fn validate_full(data: &[u8]) -> Result<Image, Error> {
    let mut decoder = jpeg_decoder::Decoder::new(data);
    decoder.decode().map_err(anyhow::Error::from)?;
    image_of(&decoder)
}

#[cfg(test)]
mod tests;

// Adapted from ichyo/isucon2026-public, b7213c7121aa6b9a87f875396a61d02717ca9cc7,
// webapp-rs/src/jpeg.rs:71-869 (fast module). See runs/analysis/V101-J1.md for scope.
// Keeps all entropy checks; unsupported or uncertain inputs use validate_scaled.
mod fast {
    use super::Image as Dims;
    use std::cell::RefCell;

    /// Images larger than this in either dimension go to jpeg-decoder (they are rejected by every caller
    /// anyway, and it keeps all loop arithmetic far from jpeg-decoder's u16 wrap-arounds).
    const MAX_DIM: u16 = 4096;

    const SOF0: u8 = 0xC0;
    const SOF1: u8 = 0xC1;
    const DHT: u8 = 0xC4;
    const RST0: u8 = 0xD0;
    const RST7: u8 = 0xD7;
    const SOI: u8 = 0xD8;
    const EOI: u8 = 0xD9;
    const SOS: u8 = 0xDA;
    const DQT: u8 = 0xDB;
    const DRI: u8 = 0xDD;
    const APP0: u8 = 0xE0;
    const APP14: u8 = 0xEE;
    const APP15: u8 = 0xEF;
    const COM: u8 = 0xFE;

    struct Reader<'a> {
        d: &'a [u8],
        p: usize,
    }

    impl<'a> Reader<'a> {
        #[inline]
        fn u8(&mut self) -> Option<u8> {
            let b = *self.d.get(self.p)?;
            self.p += 1;
            Some(b)
        }
        #[inline]
        fn u16(&mut self) -> Option<u16> {
            let b = self.bytes(2)?;
            Some(u16::from_be_bytes([b[0], b[1]]))
        }
        #[inline]
        fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
            let end = self.p.checked_add(n)?;
            let b = self.d.get(self.p..end)?;
            self.p = end;
            Some(b)
        }
        /// parser.rs `read_length`: big-endian length including itself, must be ≥ 2.
        fn length(&mut self) -> Option<usize> {
            let l = self.u16()? as usize;
            if l < 2 {
                return None;
            }
            Some(l - 2)
        }
        /// decoder.rs `read_marker`: skips any bytes up to 0xFF, fill bytes, and stuffed 0xFF00.
        fn marker(&mut self) -> Option<u8> {
            loop {
                let rest = &self.d[self.p.min(self.d.len())..];
                let i = rest.iter().position(|&byte| byte == 0xFF)?;
                self.p += i + 1;
                let mut b = self.u8()?;
                while b == 0xFF {
                    b = self.u8()?;
                }
                if b != 0x00 {
                    return Some(b);
                }
            }
        }
    }

    #[derive(Clone, Copy)]
    struct Component {
        id: u8,
        h: u8,
        v: u8,
        tq: u8,
        block_w: u32,
        block_h: u32,
    }

    struct Frame {
        baseline: bool,
        width: u16,
        height: u16,
        mcu_w: u32,
        mcu_h: u32,
        comps: Vec<Component>,
    }

    const LUT_BITS: u32 = 11;

    /// `Huff::ac` entry: bits to consume (5) | coefficient-index advance (6) << 5 | kind << 11. The entry
    /// applies only if index + advance ≤ 64, which is exactly when jpeg-decoder would read all of its
    /// symbols without hitting the end of the block (no run-length overflow).
    const AC_MORE: u16 = 1 << 11; // one or two coefficients, block continues
    const AC_END: u16 = 2 << 11; // optionally one coefficient, then EOB (EOBRUN 0): block ends

    /// Canonical Huffman table (huffman.rs `HuffmanTable`): LUT for codes ≤ LUT_BITS, maxcode/delta
    /// for longer codes. `decode` returns exactly the (length, symbol) jpeg-decoder's `decode` returns.
    struct Huff {
        /// (code length << 8) | symbol; 0 = code longer than LUT_BITS (or no code)
        lut: [u16; 1 << LUT_BITS],
        /// AC tables: up to two symbols per lookup, for the common cases only (a coefficient, a
        /// coefficient + coefficient, a coefficient + EOB, EOB); 0 = take the symbol-by-symbol path.
        ac: [u16; 1 << LUT_BITS],
        maxcode: [i32; 17],
        delta: [i32; 17],
        values: [u8; 256],
    }

    impl Huff {
        /// huffman.rs `HuffmanTable::new` + `derive_huffman_codes` (the only error: over-subscribed lengths).
        fn new(counts: &[u8], values: &[u8], is_ac: bool) -> Option<Box<Huff>> {
            let mut t = Self::canonical(counts, values)?;
            if is_ac {
                t.build_ac();
            }
            Some(t)
        }

        fn build_ac(&mut self) {
            for p in 0..1usize << LUT_BITS {
                let e1 = self.lut[p];
                self.ac[p] = 0;
                if e1 == 0 {
                    continue;
                }
                let (len1, r1, s1) = ((e1 >> 8) as u32, ((e1 >> 4) & 15) as u32, (e1 & 15) as u32);
                if s1 == 0 {
                    if r1 == 0 {
                        self.ac[p] = AC_END | len1 as u16; // EOB
                    }
                    continue; // ZRL / EOBRUN > 0: symbol path
                }
                let t1 = len1 + s1;
                let mut e = AC_MORE | ((r1 + 1) << 5) as u16 | t1 as u16;
                if t1 < LUT_BITS {
                    // a second symbol whose code lies entirely within the looked-up bits
                    let e2 = self.lut[(p << t1) & ((1 << LUT_BITS) - 1)];
                    let len2 = (e2 >> 8) as u32;
                    if e2 != 0 && len2 <= LUT_BITS - t1 {
                        let (r2, s2) = (((e2 >> 4) & 15) as u32, (e2 & 15) as u32);
                        if s2 == 0 && r2 == 0 {
                            // "advance" r1 + 2: the EOB is only read if the index after the
                            // coefficient is still < 64 (the block ends either way)
                            e = AC_END | ((r1 + 2) << 5) as u16 | (t1 + len2) as u16;
                        } else if s2 != 0 {
                            e = AC_MORE | ((r1 + r2 + 2) << 5) as u16 | (t1 + len2 + s2) as u16;
                        }
                    }
                }
                self.ac[p] = e;
            }
        }

        fn canonical(counts: &[u8], values: &[u8]) -> Option<Box<Huff>> {
            let mut t = Box::new(Huff {
                lut: [0; 1 << LUT_BITS],
                ac: [0; 1 << LUT_BITS],
                maxcode: [-1; 17],
                delta: [0; 17],
                values: [0; 256],
            });
            t.values[..values.len()].copy_from_slice(values);
            let mut k = 0usize; // symbol index
            let mut code: u32 = 0;
            let mut code_size: u32 = 0;
            let mut first = true;
            for len in 1..=16u32 {
                let n = counts[len as usize - 1] as usize;
                if n == 0 {
                    continue;
                }
                if first {
                    // derive_huffman_codes starts at code 0 with code_size = huffsize[0]
                    code_size = len;
                    first = false;
                }
                while code_size < len {
                    code <<= 1;
                    code_size += 1;
                }
                t.delta[len as usize] = k as i32 - code as i32;
                for _ in 0..n {
                    if code >= (1u32 << len) {
                        return None; // "bad huffman code length"
                    }
                    if len <= LUT_BITS {
                        let shift = LUT_BITS - len;
                        let start = (code << shift) as usize;
                        let e = ((len as u16) << 8) | values[k] as u16;
                        for x in &mut t.lut[start..start + (1usize << shift)] {
                            *x = e;
                        }
                    }
                    code += 1;
                    k += 1;
                }
                t.maxcode[len as usize] = code as i32 - 1;
            }
            Some(t)
        }

        /// `bits`: the next ≥ 16 bits of the stream, left-aligned. Returns (length, symbol).
        #[inline(always)]
        fn decode(&self, bits: u64) -> Option<(u32, u32)> {
            let e = self.lut[(bits >> (64 - LUT_BITS)) as usize];
            if e != 0 {
                return Some(((e >> 8) as u32, (e & 0xFF) as u32));
            }
            self.decode_slow(bits)
        }

        #[cold]
        fn decode_slow(&self, bits: u64) -> Option<(u32, u32)> {
            let code16 = (bits >> 48) as i32;
            for len in LUT_BITS + 1..=16 {
                let c = code16 >> (16 - len);
                if c <= self.maxcode[len as usize] {
                    return Some((
                        len,
                        self.values[(c + self.delta[len as usize]) as usize] as u32,
                    ));
                }
            }
            None // "failed to decode huffman code"
        }
    }

    /// Bit reader over one de-stuffed entropy-coded segment followed by zeros (jpeg-decoder's
    /// `HuffmanDecoder` feeds zero bits once it has hit the marker that ends the segment).
    /// `BRANCHLESS`: refill before every symbol (faster on x86-64) instead of only when < 32 bits are left;
    /// both decode the same bit stream (a refill with ≥ 56 bits buffered re-ORs bits that are already there).
    struct Bits<'a, const BRANCHLESS: bool> {
        buf: &'a [u8],
        i: usize,
        bits: u64,
        n: u32,
    }

    impl<'a, const BRANCHLESS: bool> Bits<'a, BRANCHLESS> {
        fn new(buf: &'a [u8]) -> Self {
            Bits {
                buf,
                i: 0,
                bits: 0,
                n: 0,
            }
        }
        /// Brings `n` to 56..=63. `buf` ends with ≥ 8 zero bytes, so any 8-byte window that does not fit
        /// lies entirely in the zero tail.
        #[inline(always)]
        fn refill(&mut self) {
            let x = match self.buf.get(self.i..self.i + 8) {
                Some(b) => u64::from_be_bytes(b.try_into().unwrap()),
                None => 0,
            };
            self.bits |= x >> self.n;
            let k = (63 - self.n) >> 3;
            self.i += k as usize;
            self.n += k * 8;
        }
        #[inline(always)]
        fn ensure32(&mut self) {
            if BRANCHLESS || self.n < 32 {
                self.refill();
            }
        }
        #[inline(always)]
        fn consume(&mut self, c: u32) {
            debug_assert!(c <= self.n);
            self.bits <<= c;
            self.n -= c;
        }
        /// Bits consumed so far.
        fn consumed(&self) -> u64 {
            self.i as u64 * 8 - self.n as u64
        }
    }

    /// One block of a sequential scan (decoder.rs `decode_block` with spectral selection 0..64, Al = 0;
    /// huffman.rs `decode`, `decode_fast_ac`, `get_bits`, `receive_extend`). Only bit consumption and the
    /// error conditions matter: DC magnitude category > 11, or no Huffman code matching.
    #[inline(always)]
    fn block<const BL: bool>(
        b: &mut Bits<BL>,
        dc: &Huff,
        ac: &Huff,
        eob_run: &mut u32,
    ) -> Option<()> {
        b.ensure32();
        let (len, s) = dc.decode(b.bits)?;
        if s > 11 {
            return None; // "invalid DC difference magnitude category"
        }
        b.consume(len + s);
        if *eob_run > 0 {
            *eob_run -= 1;
            return Some(());
        }
        let mut k = 1u32;
        while k < 64 {
            b.ensure32();
            // common cases, up to two symbols at once; exactly the bits the symbol-by-symbol path below
            // consumes as long as the coefficient index stays ≤ 64
            let e = ac.ac[(b.bits >> (64 - LUT_BITS)) as usize] as u32;
            let adv = (e >> 5) & 63;
            if e != 0 && k + adv <= 64 {
                b.consume(e & 31);
                k += adv;
                if e & AC_END as u32 != 0 {
                    break; // EOBRUN = 0 (it is 0 here already)
                }
                continue;
            }
            let (len, rs) = ac.decode(b.bits)?;
            let r = rs >> 4;
            let s = rs & 15;
            if s == 0 {
                b.consume(len);
                if r == 15 {
                    k += 16;
                    continue;
                }
                // end of band: EOBRUN (also for r > 0 in a sequential scan, like jpeg-decoder)
                *eob_run = (1 << r) - 1;
                if r > 0 {
                    *eob_run += (b.bits >> (64 - r)) as u32;
                    b.consume(r);
                }
                break;
            }
            k += r;
            if k >= 64 {
                // jpeg-decoder's `decode_fast_ac` (taken iff code length + size ≤ 8) consumes the
                // magnitude bits before this check; its slow path does not.
                b.consume(if len + s <= 8 { len + s } else { len });
                break;
            }
            b.consume(len + s);
            k += 1;
        }
        Some(())
    }

    /// Entropy-coded segment starting at `p`: de-stuffed bytes (+ 8 zero bytes) into `out`; returns
    /// (marker code that ends it, position after the marker). `None` (= let jpeg-decoder decide) if the
    /// data ends first, or on FF FF.. 00 (an error in jpeg-decoder's `read_bits` iff it reads that far).
    fn segment(d: &[u8], mut p: usize, out: &mut Vec<u8>) -> Option<(u8, usize)> {
        out.clear();
        loop {
            let i = d.get(p..)?.iter().position(|&byte| byte == 0xFF)?;
            out.extend_from_slice(&d[p..p + i]);
            p += i;
            let mut q = p + 1;
            let mut b = *d.get(q)?;
            if b == 0x00 {
                out.push(0xFF);
                p += 2;
                continue;
            }
            while b == 0xFF {
                q += 1;
                b = *d.get(q)?;
            }
            if b == 0x00 {
                return None; // "FF 00 found where marker was expected"
            }
            out.extend_from_slice(&[0u8; 8]);
            return Some((b, q + 1));
        }
    }

    struct State {
        frame: Option<Frame>,
        dc: [Option<Box<Huff>>; 4],
        ac: [Option<Box<Huff>>; 4],
        qt: [bool; 4],
        restart_interval: u16,
        is_jfif: bool,
        adobe: Option<u8>,
        has_data: [bool; 4],
    }

    /// Measured on the c5 Cascade Lake: branchless refill ~13% faster; on Apple M the conditional one is.
    const BRANCHLESS_REFILL: bool = cfg!(target_arch = "x86_64");

    thread_local! {
        static SEG: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    }

    pub fn validate(d: &[u8]) -> Option<Dims> {
        validate_variant::<BRANCHLESS_REFILL>(d)
    }

    pub(super) fn validate_variant<const BL: bool>(d: &[u8]) -> Option<Dims> {
        SEG.with(|seg| {
            let mut seg = seg.try_borrow_mut().ok()?;
            let res = validate_with::<BL>(d, &mut seg);
            if seg.capacity() > 8 << 20 {
                *seg = Vec::new();
            }
            res
        })
    }

    fn validate_with<const BL: bool>(d: &[u8], seg: &mut Vec<u8>) -> Option<Dims> {
        // decode_internal: "first two bytes are not an SOI marker"
        if d.len() < 2 || d[0] != 0xFF || d[1] != SOI {
            return None;
        }
        let mut r = Reader { d, p: 2 };
        let mut st = State {
            frame: None,
            dc: [None, None, None, None],
            ac: [None, None, None, None],
            qt: [false; 4],
            restart_interval: 0,
            is_jfif: false,
            adobe: None,
            has_data: [false; 4],
        };
        let mut previous = SOI;
        let mut pending: Option<u8> = None;
        loop {
            let m = match pending.take() {
                Some(m) => m,
                None => r.marker()?,
            };
            match m {
                SOF0 | SOF1 => {
                    if st.frame.is_some() {
                        return None; // hierarchical
                    }
                    st.frame = Some(parse_sof(&mut r, m == SOF0)?);
                }
                SOS => {
                    let scan = parse_sos(&mut r, st.frame.as_ref()?)?;
                    let (m, p) = decode_scan::<BL>(&mut st, &scan, d, r.p, seg)?;
                    r.p = p;
                    pending = Some(m);
                }
                DQT => parse_dqt(&mut r, &mut st.qt)?,
                DHT => parse_dht(&mut r, &mut st)?,
                DRI => {
                    // parse_dri
                    if r.length()? != 2 {
                        return None;
                    }
                    st.restart_interval = r.u16()?;
                }
                COM => {
                    let l = r.length()?;
                    r.bytes(l)?;
                }
                APP0..=APP15 => parse_app(&mut r, m, &mut st)?,
                RST0..=RST7 => {
                    // "RST found outside of entropy-coded data"
                    if previous != SOS {
                        return None;
                    }
                }
                EOI => break,
                // other SOFn (progressive / lossless / arithmetic / differential), DAC, DNL, DHP, EXP,
                // SOI, TEM, RES, JPG, JPGn: errors or unsupported here
                _ => return None,
            }
            previous = m;
        }
        // decode_planes / compute_image
        let f = st.frame.as_ref()?;
        if (0..f.comps.len()).any(|i| !st.has_data[i]) {
            return None; // "not all components have data"
        }
        if f.comps.len() != 1 && !color_transform_ok(&st, f) {
            return None;
        }
        Some(Dims {
            width: f.width,
            height: f.height,
        })
    }

    /// decoder.rs `determine_color_transform` + `choose_color_convert_func` (3 or 4 components).
    fn color_transform_ok(st: &State, f: &Frame) -> bool {
        #[derive(PartialEq)]
        enum T {
            Rgb,
            YCbCr,
            Cmyk,
            Ycck,
            Unsupported,
        }
        let n = f.comps.len();
        let t = (|| {
            if n == 3 {
                match (f.comps[0].id, f.comps[1].id, f.comps[2].id) {
                    (1, 2, 3) => return T::YCbCr,
                    (1, 34, 35) | (114, 103, 98) => return T::Unsupported, // JcsBgYcc / JcsBgRgb
                    (82, 71, 66) => return T::Rgb,
                    _ => {}
                }
                if st.is_jfif {
                    return T::YCbCr;
                }
            }
            match st.adobe {
                Some(0) => {
                    if n == 3 {
                        return T::Rgb;
                    } else if n == 4 {
                        return T::Cmyk;
                    }
                }
                Some(1) => return T::YCbCr,
                Some(2) => return T::Ycck,
                Some(_) => return T::Unsupported, // unreachable: rejected in parse_app
                None => {
                    if n == 4 {
                        return T::Cmyk;
                    }
                }
            }
            if n == 4 {
                T::Ycck
            } else if n == 3 {
                T::YCbCr
            } else {
                T::Unsupported
            }
        })();
        match n {
            3 => t == T::Rgb || t == T::YCbCr,
            4 => t == T::Cmyk || t == T::Ycck,
            _ => false,
        }
    }

    /// parser.rs `parse_sof` (SOF0/SOF1 = Huffman sequential DCT) + the checks in decode_internal.
    fn parse_sof(r: &mut Reader, baseline: bool) -> Option<Frame> {
        let length = r.length()?;
        if length <= 6 {
            return None;
        }
        // 8-bit only (12-bit: error in baseline, unsupported otherwise; others invalid for DCT)
        if r.u8()? != 8 {
            return None;
        }
        let height = r.u16()?;
        let width = r.u16()?;
        if height == 0 || width == 0 {
            return None; // DNL unsupported / zero width
        }
        if height > MAX_DIM || width > MAX_DIM {
            return None;
        }
        let count = r.u8()? as usize;
        if count == 0 || length != 6 + 3 * count {
            return None;
        }
        let mut comps: Vec<Component> = Vec::with_capacity(count);
        for _ in 0..count {
            let id = r.u8()?;
            if comps.iter().any(|c| c.id == id) {
                return None;
            }
            let hv = r.u8()?;
            let (h, v) = (hv >> 4, hv & 15);
            if !(1..=4).contains(&h) || !(1..=4).contains(&v) {
                return None;
            }
            let tq = r.u8()?;
            if tq > 3 {
                return None;
            }
            comps.push(Component {
                id,
                h,
                v,
                tq,
                block_w: 0,
                block_h: 0,
            });
        }
        if count != 1 && count != 3 && count != 4 {
            return None; // UnsupportedFeature::ComponentCount
        }
        // update_component_sizes
        let h_max = comps.iter().map(|c| c.h).max().unwrap();
        let v_max = comps.iter().map(|c| c.v).max().unwrap();
        let mcu_w = (width as u32).div_ceil(h_max as u32 * 8);
        let mcu_h = (height as u32).div_ceil(v_max as u32 * 8);
        for c in &mut comps {
            c.block_w = mcu_w * c.h as u32;
            c.block_h = mcu_h * c.v as u32;
        }
        // Upsampler::new / choose_upsampler at the full image size
        for c in &comps {
            let h1 = c.h == h_max || width == 1;
            let v1 = c.v == v_max || height == 1;
            let h2 = c.h * 2 == h_max;
            let v2 = c.v * 2 == v_max;
            let simple = (h1 || h2) && (v1 || v2);
            if !simple && (h_max % c.h != 0 || v_max % c.v != 0) {
                return None; // NonIntegerSubsamplingRatio
            }
        }
        Some(Frame {
            baseline,
            width,
            height,
            mcu_w,
            mcu_h,
            comps,
        })
    }

    struct Scan {
        /// frame component index, dc table, ac table
        comps: Vec<(usize, usize, usize)>,
    }

    /// parser.rs `parse_sos` for a sequential frame.
    fn parse_sos(r: &mut Reader, f: &Frame) -> Option<Scan> {
        let length = r.length()?;
        if length == 0 {
            return None;
        }
        let count = r.u8()? as usize;
        if count == 0 || count > 4 || length != 4 + 2 * count {
            return None;
        }
        let mut comps: Vec<(usize, usize, usize)> = Vec::with_capacity(count);
        for _ in 0..count {
            let id = r.u8()?;
            let idx = f.comps.iter().position(|c| c.id == id)?;
            if comps.iter().any(|c| c.0 == idx) {
                return None; // duplicate
            }
            if idx < comps.iter().map(|c| c.0).max().unwrap_or(0) {
                return None; // order
            }
            let b = r.u8()?;
            let (td, ta) = ((b >> 4) as usize, (b & 15) as usize);
            if td > 3 || (f.baseline && td > 1) || ta > 3 || (f.baseline && ta > 1) {
                return None;
            }
            comps.push((idx, td, ta));
        }
        let blocks_per_mcu: u32 = comps
            .iter()
            .map(|c| f.comps[c.0].h as u32 * f.comps[c.0].v as u32)
            .sum();
        if count > 1 && blocks_per_mcu > 10 {
            return None;
        }
        let ss = r.u8()?;
        let mut se = r.u8()?;
        let b = r.u8()?;
        let (ah, al) = (b >> 4, b & 15);
        if al >= 8 {
            return None; // point transform ≥ precision
        }
        if se == 0 {
            se = 63;
        }
        if ss != 0 || se != 63 || ah != 0 || al != 0 {
            return None;
        }
        Some(Scan { comps })
    }

    /// parser.rs `parse_dqt`.
    fn parse_dqt(r: &mut Reader, qt: &mut [bool; 4]) -> Option<()> {
        let mut length = r.length()?;
        let mut defined = [false; 4];
        while length > 0 {
            let b = r.u8()?;
            let (pq, tq) = ((b >> 4) as usize, (b & 15) as usize);
            if pq > 1 || tq > 3 || length < 65 + 64 * pq {
                return None;
            }
            let t = r.bytes(64 * (1 + pq))?;
            let zero = if pq == 0 {
                t.contains(&0)
            } else {
                t.as_chunks::<2>().0.iter().any(|c| c == &[0, 0])
            };
            if zero {
                return None;
            }
            defined[tq] = true;
            length -= 65 + 64 * pq;
        }
        for i in 0..4 {
            qt[i] |= defined[i];
        }
        Some(())
    }

    /// parser.rs `parse_dht`.
    fn parse_dht(r: &mut Reader, st: &mut State) -> Option<()> {
        let mut length = r.length()?;
        let is_baseline = st.frame.as_ref().map(|f| f.baseline);
        let mut dc: [Option<Box<Huff>>; 4] = [None, None, None, None];
        let mut ac: [Option<Box<Huff>>; 4] = [None, None, None, None];
        while length > 17 {
            let b = r.u8()?;
            let (class, index) = (b >> 4, (b & 15) as usize);
            if class > 1 || (is_baseline == Some(true) && index > 1) || index > 3 {
                return None;
            }
            let counts = r.bytes(16)?;
            let size: usize = counts.iter().map(|&c| c as usize).sum();
            if size == 0 || size > 256 || size > length - 17 {
                return None;
            }
            let values = r.bytes(size)?;
            let t = Huff::new(counts, values, class == 1)?;
            if class == 0 {
                dc[index] = Some(t);
            } else {
                ac[index] = Some(t);
            }
            length -= 17 + size;
        }
        if length != 0 {
            return None;
        }
        for i in 0..4 {
            if let Some(t) = dc[i].take() {
                st.dc[i] = Some(t);
            }
            if let Some(t) = ac[i].take() {
                st.ac[i] = Some(t);
            }
        }
        Some(())
    }

    /// parser.rs `parse_app`: needs `length` bytes; JFIF / AVI1 / Adobe are interpreted.
    fn parse_app(r: &mut Reader, m: u8, st: &mut State) -> Option<()> {
        let length = r.length()?;
        let seg = r.bytes(length)?;
        if m == APP0 && length >= 5 {
            if &seg[..5] == b"JFIF\0" {
                st.is_jfif = true;
            } else if &seg[..5] == b"AVI1\0" {
                return None; // MJPEG (default Huffman tables): leave to jpeg-decoder
            }
        } else if m == APP14 && length >= 12 && &seg[..6] == b"Adobe\0" {
            if seg[11] > 2 {
                return None; // "invalid color transform in adobe app segment"
            }
            st.adobe = Some(seg[11]);
        }
        Some(())
    }

    /// decoder.rs `decode_scan` for a sequential Huffman scan. Returns the marker that follows the scan
    /// and the position after it.
    fn decode_scan<const BL: bool>(
        st: &mut State,
        scan: &Scan,
        d: &[u8],
        start: usize,
        seg: &mut Vec<u8>,
    ) -> Option<(u8, usize)> {
        let f = st.frame.as_ref()?;
        // "use of unset quantization table", "scan makes use of unset dc/ac huffman table"
        let mut tables: Vec<(&Huff, &Huff)> = Vec::with_capacity(4);
        for &(ci, td, ta) in &scan.comps {
            if !st.qt[f.comps[ci].tq as usize] {
                return None;
            }
            tables.push((st.dc[td].as_deref()?, st.ac[ta].as_deref()?));
        }
        // blocks of one MCU, in order
        let interleaved = scan.comps.len() > 1;
        let mut mcu: Vec<(&Huff, &Huff)> = Vec::with_capacity(10);
        let (max_x, max_y) = if interleaved {
            for (k, &(ci, _, _)) in scan.comps.iter().enumerate() {
                let c = &f.comps[ci];
                for _ in 0..c.h as u32 * c.v as u32 {
                    mcu.push(tables[k]);
                }
            }
            (f.mcu_w, f.mcu_h)
        } else {
            mcu.push(tables[0]);
            let c = &f.comps[scan.comps[0].0];
            (c.block_w, c.block_h)
        };
        // jpeg-decoder's loops stop at mcu * 8 >= image size (in pixels, not MCUs)
        let max_y = max_y.min((f.height as u32).div_ceil(8));
        let max_x = max_x.min((f.width as u32).div_ceil(8));

        let restart = st.restart_interval as u32;
        let mut mcus_left = restart;
        let mut expected_rst = 0u8;
        let mut eob_run = 0u32;

        let (mut marker, mut pos) = segment(d, start, seg)?;
        let mut b = Bits::<BL>::new(&seg[..]);
        for _y in 0..max_y {
            for _x in 0..max_x {
                if restart > 0 {
                    if mcus_left == 0 {
                        // take_marker: jpeg-decoder has certainly reached the RST marker iff fewer than 57
                        // unread data bits remain in the segment (its refill stops at > 56 buffered bits).
                        let data_bits = (seg.len() as u64 - 8) * 8;
                        if data_bits > b.consumed() + 56 || marker != RST0 + expected_rst {
                            return None;
                        }
                        let (m, p) = segment(d, pos, seg)?;
                        marker = m;
                        pos = p;
                        b = Bits::<BL>::new(&seg[..]);
                        eob_run = 0;
                        expected_rst = (expected_rst + 1) % 8;
                        mcus_left = restart;
                    }
                    mcus_left -= 1;
                }
                for &(dc, ac) in &mcu {
                    block(&mut b, dc, ac, &mut eob_run)?;
                }
            }
        }
        // After the scan jpeg-decoder skips RST markers with a slightly different loop than the main
        // one; a scan ended by RST is left to it.
        if (RST0..=RST7).contains(&marker) {
            return None;
        }
        for &(ci, _, _) in &scan.comps {
            st.has_data[ci] = true;
        }
        Some((marker, pos))
    }
}
