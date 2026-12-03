use std::collections::HashMap;
use std::fmt::Write as _;
use std::hash::{BuildHasherDefault, Hash, Hasher};
use std::sync::{LazyLock, RwLock};

use anyhow::anyhow;
use base64::display::Base64Display;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use chrono::{TimeDelta, Utc};
use hmac::{Hmac, Mac};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use sha2::Sha256;

use crate::api_error::Error;

pub const IMAGE_URL_LIFETIME: TimeDelta = TimeDelta::hours(24);
pub const IMAGE_SIGNATURE_ITERATIONS: usize = 1000;

const PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~')
    .remove(b'$')
    .remove(b'&')
    .remove(b'+')
    .remove(b':')
    .remove(b'=')
    .remove(b'@');

pub fn image_signing_key(secret_key_hash: &str) -> Result<Vec<u8>, Error> {
    image_signing_key_bytes(secret_key_hash).map(|key| key.to_vec())
}

/// 画像 GET の検査用：鍵を確保せずに 32 バイトで返す（64 文字の hex のときだけ。判定は `image_signing_key` と同じ）
pub fn image_signing_key_bytes(secret_key_hash: &str) -> Result<[u8; 32], Error> {
    let mut key = [0u8; 32];
    hex::decode_to_slice(secret_key_hash, &mut key)
        .map_err(|_| Error::from(anyhow!("invalid image signing key")))?;
    Ok(key)
}

/// 画像 URL の exp：i64 として読め、`exp.to_string() == text`（先頭の `+`・余分な 0・`-0` を拒む）ときだけ。確保しない
pub fn canonical_exp(text: &str) -> Option<i64> {
    let exp: i64 = text.parse().ok()?;
    let digits = text.strip_prefix('-').unwrap_or(text);
    let canonical = !text.starts_with('+')
        && if digits == "0" {
            digits.len() == text.len()
        } else {
            !digits.starts_with('0')
        };
    canonical.then_some(exp)
}

/// 画像 URL の sig：URL-safe・padding 無しの base64 で 32 バイト、かつ再符号化が入力と一致するときだけ。確保しない
pub fn decode_signature(text: &str) -> Option<[u8; 32]> {
    use base64::Engine as _;
    if text.len() != 43 {
        return None;
    }
    let mut decoded = [0u8; 48];
    if URL_SAFE_NO_PAD.decode_slice(text, &mut decoded).ok()? != 32 {
        return None;
    }
    let mut signature = [0u8; 32];
    signature.copy_from_slice(&decoded[..32]);
    let mut encoded = [0u8; 48];
    let len = URL_SAFE_NO_PAD.encode_slice(signature, &mut encoded).ok()?;
    (encoded[..len] == *text.as_bytes()).then_some(signature)
}

// 署名は (鍵, 画像ID, exp) で決まるので、同じ組の再計算を避ける。署名時に入れた値は画像 GET の検証でも使われる。
//
// perf-1（implementer-02）：鍵は 32 バイト、画像 ID は UUID なので、キーを固定長（確保なし）にし、
// 1 つの Mutex でなく 64 分割の RwLock で引く（フィードの 1 応答で画像 URL を何十件も作るため、
// 当たりでも鍵の Vec と ID の String を確保して 1 つのロックを取り合っていた）。UUID v4 は乱数なので
// ハッシュは下位 64 bit をそのまま使い、分割は上位の bit で選ぶ（bucket と分割が同じ bit を見ない）。
// 鍵が 32 バイトでない・ID が UUID でない組はキャッシュせずに計算する（本番には無い）。
#[derive(Clone, Copy, PartialEq, Eq)]
struct CacheKey {
    key: [u8; 32],
    image_id: u128,
    exp: i64,
}

impl CacheKey {
    fn new(key: &[u8], image_id: &str, exp: i64) -> Option<Self> {
        Some(Self {
            key: key.try_into().ok()?,
            image_id: crate::image_pack::canonical_uuid(image_id)?,
            exp,
        })
    }

    fn shard(&self) -> usize {
        // P5：UUIDv7 は上位が時刻なので、無作為な下位ビットで区画を選ぶ（v4 でも下位は無作為）
        (self.image_id as usize) & ((1 << SIGNATURE_SHARD_BITS) - 1)
    }
}

impl Hash for CacheKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let key = u64::from_le_bytes(self.key[..8].try_into().unwrap());
        state.write_u64(
            (self.image_id as u64)
                ^ ((self.image_id >> 64) as u64).rotate_left(23)
                ^ key.rotate_left(41)
                ^ (self.exp as u64).rotate_left(7),
        );
    }
}

/// CacheKey が渡す 64 bit をそのまま使う（SipHash を通さない）
#[derive(Default)]
struct KeyHasher(u64);

impl Hasher for KeyHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.0 = self.0.rotate_left(8) ^ u64::from(*byte);
        }
    }

    fn write_u64(&mut self, value: u64) {
        self.0 = value;
    }
}

type Shard = RwLock<HashMap<CacheKey, [u8; 32], BuildHasherDefault<KeyHasher>>>;

const SIGNATURE_SHARD_BITS: u32 = 6;
const SIGNATURE_SHARDS: usize = 1 << SIGNATURE_SHARD_BITS;
/// 全体の上限（旧 200,000）を分割ごとに分ける。超えたらその分割だけ捨てる
const SIGNATURE_SHARD_LIMIT: usize = 200_000 / SIGNATURE_SHARDS;

static SIGNATURE_CACHE: LazyLock<Vec<Shard>> = LazyLock::new(|| {
    (0..SIGNATURE_SHARDS)
        .map(|_| RwLock::new(HashMap::default()))
        .collect()
});

fn cached_signature(cache_key: &CacheKey) -> Option<[u8; 32]> {
    SIGNATURE_CACHE[cache_key.shard()]
        .read()
        .unwrap()
        .get(cache_key)
        .copied()
}

fn store_signature(cache_key: CacheKey, signature: [u8; 32]) {
    let mut shard = SIGNATURE_CACHE[cache_key.shard()].write().unwrap();
    if shard.len() >= SIGNATURE_SHARD_LIMIT {
        // 延長戦 7：分割ごと捨てた回数（多ければ捨てた署名の計算し直しが手元の CPU を使っている）
        crate::phase::SIGN_CACHE_CLEAR.record(std::time::Duration::ZERO);
        shard.clear();
    }
    shard.insert(cache_key, signature);
}

/// 案 8：持ち主（asia1）から受け取った署名。URL を出す側（`image_signature`）だけが使い、画像 GET の検査
/// （`image_signature_for_verify*`）は使わない。誤った値が入っても、その URL の GET が 403 になるだけで、検査を
/// すり抜ける署名にはならない（受け入れは接続元を asia1 に限った待受だけ）
static SIGN_HINTS: LazyLock<Vec<Shard>> = LazyLock::new(|| {
    (0..SIGNATURE_SHARDS)
        .map(|_| RwLock::new(HashMap::default()))
        .collect()
});

fn hinted_signature(cache_key: &CacheKey) -> Option<[u8; 32]> {
    SIGN_HINTS[cache_key.shard()]
        .read()
        .unwrap()
        .get(cache_key)
        .copied()
}

fn store_hint(cache_key: CacheKey, signature: [u8; 32]) {
    let mut shard = SIGN_HINTS[cache_key.shard()].write().unwrap();
    if shard.len() >= SIGNATURE_SHARD_LIMIT {
        shard.clear();
    }
    shard.insert(cache_key, signature);
}

/// census：署名のキャッシュの件数
pub fn cache_entries() -> usize {
    SIGNATURE_CACHE
        .iter()
        .map(|shard| shard.read().unwrap().len())
        .sum()
}

/// 応答に載せる署名（署名を作る側）
pub fn image_signature(key: &[u8], image_id: &str, exp: i64) -> [u8; 32] {
    signature_counted(key, image_id, exp, &crate::phase::SIGN_LOCAL)
}

/// 画像 GET で URL の署名と比べる値（検証する側）。exp は URL の値なので、事前計算・キャッシュに無い組もある
pub fn image_signature_for_verify(key: &[u8], image_id: &str, exp: i64) -> [u8; 32] {
    signature_counted(key, image_id, exp, &crate::phase::SIGN_LOCAL_VERIFY)
}

/// A2'：画像 GET の検査（async）。事前計算にもキャッシュにも無ければ、送り先（asia2 の検証サービス、
/// `ISUREAL_SIGN_VERIFY_REMOTE`）に計算を頼み、届かなければ従来どおり手元で計算する。結果は同じ
pub async fn image_signature_for_verify_async(key: &[u8], image_id: &str, exp: i64) -> [u8; 32] {
    if let Some(signature) = known_signature(key, image_id, exp) {
        return signature;
    }
    if let Some(signature) = crate::jpeg::verify_signature_remote(key, image_id, exp).await {
        if let Some(cache_key) = CacheKey::new(key, image_id, exp) {
            classify_verify_miss(&cache_key);
            store_signature(cache_key, signature);
        }
        return signature;
    }
    let started = std::time::Instant::now();
    if let Some(signature) = crate::signature_batch::try_signature(key, image_id, exp).await {
        crate::phase::SIGN_LOCAL_VERIFY.since(started);
        if let Some(cache_key) = CacheKey::new(key, image_id, exp) {
            classify_verify_miss(&cache_key);
            store_signature(cache_key, signature);
        }
        return signature;
    }
    image_signature_for_verify(key, image_id, exp)
}

/// 事前計算の表かキャッシュにある署名
fn known_signature(key: &[u8], image_id: &str, exp: i64) -> Option<[u8; 32]> {
    crate::sign_precompute::lookup(key, image_id, exp)
        .or_else(|| CacheKey::new(key, image_id, exp).and_then(|key| cached_signature(&key)))
}

/// 延長戦 7：事前計算にもキャッシュにも無く、手元で HMAC×1000 を計算した件数と所要を、作る側・検証する側に分けて数える
/// （E398 で署名を欧米へ頼んだ後も asia1 の perf に sha256_compress が約 4% 残る。その出どころを見分ける）
fn signature_counted(
    key: &[u8],
    image_id: &str,
    exp: i64,
    phase: &'static crate::phase::Phase,
) -> [u8; 32] {
    if let Some(signature) = crate::sign_precompute::lookup(key, image_id, exp) {
        return signature;
    }
    let cache_key = CacheKey::new(key, image_id, exp);
    if let Some(signature) = cache_key.as_ref().and_then(cached_signature) {
        return signature;
    }
    let verifying = std::ptr::eq(phase, &crate::phase::SIGN_LOCAL_VERIFY);
    if verifying && let Some(cache_key) = &cache_key {
        classify_verify_miss(cache_key);
    }
    // 案 8：URL を出す側だけ、持ち主から受け取った署名を使う（検査の側は必ず手元の値）
    if !verifying && let Some(signature) = cache_key.as_ref().and_then(hinted_signature) {
        return signature;
    }
    let started = std::time::Instant::now();
    let signature = compute_image_signature(key, image_id, exp);
    phase.since(started);
    if !verifying && let Some(cache_key) = &cache_key {
        crate::sign_site::record(
            cache_key.image_id,
            exp,
            image_exp_at(Utc::now().timestamp()),
            started.elapsed(),
        );
    }
    if let Some(cache_key) = cache_key {
        if !verifying {
            remember_issued(&cache_key);
            // 案 8：応答に載せた新しい署名を asia2 のアプリへも（ISUREAL_SIGN_PRIME_TO のときだけ）
            crate::sign_prime::offer(key, image_id, exp, signature);
        }
        store_signature(cache_key, signature);
    }
    signature
}

/// X6'：送り先で計算した署名をキャッシュに入れる（同じ組の署名を asia1 で計算し直さない）。事前計算にある組は入れない
pub fn prime(key: &[u8], image_id: &str, exp: i64, signature: [u8; 32]) {
    if crate::sign_precompute::lookup(key, image_id, exp).is_some() {
        return;
    }
    if let Some(cache_key) = CacheKey::new(key, image_id, exp) {
        remember_issued(&cache_key);
        store_signature(cache_key, signature);
        // 案 8：asia2 のアプリへも（ISUREAL_SIGN_PRIME_TO のときだけ。向こうでは URL を出す側だけが使う）
        crate::sign_prime::offer(key, image_id, exp, signature);
    }
}

/// 案 8：持ち主（asia1）が送った計算済みの署名を、URL を出す側だけの表に入れる（受け手。送り直さない。検査には使わない）
pub(crate) fn prime_from_owner(key: &[u8], image_id: &str, exp: i64, signature: [u8; 32]) {
    if crate::sign_precompute::lookup(key, image_id, exp).is_some() {
        return;
    }
    if let Some(cache_key) = CacheKey::new(key, image_id, exp) {
        store_hint(cache_key, signature);
    }
}

// ---- main の依頼（署名の検査の出どころ）：事前計算にもキャッシュにも無かった検査を理由で分けて数える ----

const ISSUED_SHARDS: usize = 16;
/// このプロセスが出した（または欧米から受けた）署名の画像 ID → 最後の exp。署名のキャッシュより大きく取り、
/// キャッシュから捨てられた組を見分ける。超えたら分割ごと捨てる（数えるだけなので結果に影響しない）
const ISSUED_SHARD_LIMIT: usize = 400_000 / ISSUED_SHARDS;

static ISSUED: LazyLock<Vec<std::sync::Mutex<HashMap<u128, i64>>>> = LazyLock::new(|| {
    (0..ISSUED_SHARDS)
        .map(|_| std::sync::Mutex::new(HashMap::new()))
        .collect()
});

/// 欧米へ頼んで、まだ届いていない署名の画像 ID（jpeg::sign_offload が入れて、届くか失敗したら外す）
static PENDING: LazyLock<std::sync::Mutex<std::collections::HashSet<u128>>> =
    LazyLock::new(Default::default);

fn issued_shard(image_id: u128) -> &'static std::sync::Mutex<HashMap<u128, i64>> {
    &ISSUED[(image_id as usize) % ISSUED_SHARDS]
}

fn remember_issued(cache_key: &CacheKey) {
    let mut shard = issued_shard(cache_key.image_id).lock().unwrap();
    if shard.len() >= ISSUED_SHARD_LIMIT {
        shard.clear();
    }
    shard.insert(cache_key.image_id, cache_key.exp);
}

/// 欧米へ署名を頼んだ（届く前の検査を数えるため）。届くか失敗したら `sign_settled`
pub fn sign_pending(image_id: &str) {
    if let Some(id) = crate::image_pack::canonical_uuid(image_id) {
        PENDING.lock().unwrap().insert(id);
    }
}

/// 欧米へ頼んだ署名がまだ届いていないか
pub fn is_sign_pending(image_id: &str) -> bool {
    crate::image_pack::canonical_uuid(image_id)
        .is_some_and(|id| PENDING.lock().unwrap().contains(&id))
}

pub fn sign_settled(image_id: &str) {
    if let Some(id) = crate::image_pack::canonical_uuid(image_id) {
        PENDING.lock().unwrap().remove(&id);
    }
}

/// 検査で外れた理由
#[derive(Debug, PartialEq, Eq)]
enum VerifyMiss {
    /// 欧米へ頼んだ署名が届く前
    Pending,
    /// このプロセスが同じ組を出したが、キャッシュから捨てられた
    Evicted,
    /// このプロセスは同じ画像を別の exp で出した（URL を出した時刻の刻みが違う）
    OtherExp,
    /// このプロセスが出していない新しい画像（UUIDv7）＝asia2・欧米の複製が出した URL
    ForeignNew,
    /// 初期の画像（v4）で、exp が今の刻みでない（事前計算の表は今の刻みだけ）
    InitialStaleExp,
    /// 初期の画像で、exp が今の刻み（表が未読み込み・表に無い組）
    InitialCurrentExp,
}

fn verify_miss_reason(
    image_id: u128,
    exp: i64,
    pending: bool,
    issued_exp: Option<i64>,
    current_exp: i64,
) -> VerifyMiss {
    if pending {
        return VerifyMiss::Pending;
    }
    match issued_exp {
        Some(issued) if issued == exp => VerifyMiss::Evicted,
        Some(_) => VerifyMiss::OtherExp,
        None if (image_id >> 76) & 0xf == 7 => VerifyMiss::ForeignNew,
        None if exp != current_exp => VerifyMiss::InitialStaleExp,
        None => VerifyMiss::InitialCurrentExp,
    }
}

fn classify_verify_miss(cache_key: &CacheKey) {
    let pending = PENDING.lock().unwrap().contains(&cache_key.image_id);
    let issued = issued_shard(cache_key.image_id)
        .lock()
        .unwrap()
        .get(&cache_key.image_id)
        .copied();
    let reason = verify_miss_reason(
        cache_key.image_id,
        cache_key.exp,
        pending,
        issued,
        image_exp_at(Utc::now().timestamp()),
    );
    use crate::phase as p;
    let phase = match reason {
        VerifyMiss::Pending => &p::SIGN_VERIFY_MISS_PENDING,
        VerifyMiss::Evicted => &p::SIGN_VERIFY_MISS_EVICTED,
        VerifyMiss::OtherExp => &p::SIGN_VERIFY_MISS_OTHER_EXP,
        VerifyMiss::ForeignNew => &p::SIGN_VERIFY_MISS_FOREIGN_NEW,
        VerifyMiss::InitialStaleExp => &p::SIGN_VERIFY_MISS_INITIAL_STALE_EXP,
        VerifyMiss::InitialCurrentExp => &p::SIGN_VERIFY_MISS_INITIAL_CURRENT_EXP,
    };
    phase.record(std::time::Duration::ZERO);
}

// HMAC-SHA256 を IMAGE_SIGNATURE_ITERATIONS 回重ねる。鍵を設定した状態を複製し、毎回の鍵処理を省く。
pub(crate) fn compute_image_signature(key: &[u8], image_id: &str, exp: i64) -> [u8; 32] {
    let keyed = Hmac::<Sha256>::new_from_slice(key).expect("HMAC accepts keys of any size");
    let mut mac = keyed.clone();
    mac.update(format!("{exp}:{image_id}").as_bytes());
    let mut value: [u8; 32] = mac.finalize().into_bytes().into();
    for _ in 1..IMAGE_SIGNATURE_ITERATIONS {
        let mut mac = keyed.clone();
        mac.update(&value);
        value = mac.finalize().into_bytes().into();
    }
    value
}

// exp をこの秒数単位に切り下げ、同じ画像の署名を一定時間使い回す（有効期限は最大でこの秒数だけ短くなる）
pub(crate) const IMAGE_URL_EXP_STEP: i64 = 3600;

/// N6：刻みの上限。exp は「今から 24h−刻み より後、24h 以内」に入る（記事では 12h 先で通過、24h 以上先で 0 点）
const IMAGE_URL_EXP_STEP_MAX: i64 = 12 * 3600;

/// N6：exp の刻み（`ISUREAL_IMAGE_EXP_STEP` 秒、既定 3600、60〜43200）。大きくすると走行中に exp が替わらず、署名の表も
/// 1 枚で済む（12h なら替わるのは 00:00・12:00 UTC だけ）。exp は時刻だけで決まるので、同じ値の全プロセスが同じ exp を
/// 出す（値が違っても署名の検証は URL の exp で行うので結果は同じで、表の当たりが減るだけ）
static EXP_STEP: LazyLock<i64> = LazyLock::new(|| {
    std::env::var("ISUREAL_IMAGE_EXP_STEP")
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|step| (60..=IMAGE_URL_EXP_STEP_MAX).contains(step))
        .unwrap_or(IMAGE_URL_EXP_STEP)
});

pub(crate) fn image_exp_step() -> i64 {
    *EXP_STEP
}

pub(crate) fn image_exp_at(timestamp: i64) -> i64 {
    exp_in_steps(timestamp, image_exp_step())
}

fn exp_in_steps(timestamp: i64, step: i64) -> i64 {
    let exp = timestamp + IMAGE_URL_LIFETIME.num_seconds();
    exp - exp.rem_euclid(step)
}

pub fn signed_image_url(image_key: &[u8], image_id: &str) -> String {
    let exp = image_exp_at(Utc::now().timestamp());
    signed_image_url_at_exp(image_key, image_id, exp)
}

pub(crate) fn signed_image_url_at_exp(image_key: &[u8], image_id: &str, exp: i64) -> String {
    // UUID の URL は約 111 bytes。署名の中間 String と URL の再確保を省く。
    let mut url = String::with_capacity(128);
    write!(
        &mut url,
        "/api/images/{}?exp={}&sig={}",
        utf8_percent_encode(image_id, PATH_SEGMENT),
        exp,
        Base64Display::new(&image_signature(image_key, image_id, exp), &URL_SAFE_NO_PAD)
    )
    .expect("writing to String cannot fail");
    url
}

#[cfg(test)]
mod tests;
