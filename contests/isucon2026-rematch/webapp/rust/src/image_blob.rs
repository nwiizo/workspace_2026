//! Durable image bodies outside PostgreSQL. Metadata and all authorization stay in DB.
use std::collections::HashSet;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use anyhow::{Context as _, bail};
use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::{Path as UrlPath, Request, State};
use axum::http::{HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use hyper_util::client::legacy::Client as HttpClient;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use sqlx::{Connection, PgConnection, PgPool};
use subtle::ConstantTimeEq;
use uuid::Uuid;

use crate::api_error::Error;

mod append;

const LOCK_ID: i64 = 0x495355424c4f42;
const KEY_HEADER: &str = "x-isureal-blob-key";
const MAX_BODY: usize = 32 * 1024 * 1024;

fn canonical_id(id: &str) -> bool {
    Uuid::parse_str(id).is_ok_and(|uuid| uuid.hyphenated().to_string() == id)
}

fn configured_key() -> anyhow::Result<String> {
    let key = std::env::var("ISUREAL_BLOB_KEY").context("ISUREAL_BLOB_KEY is required")?;
    if key.len() < 32
        || key.len() > 256
        || !key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        bail!("invalid blob key configuration");
    }
    Ok(key)
}

struct BlobClient {
    http: HttpClient<HttpConnector, Body>,
    origin: String,
    key: HeaderValue,
    write: bool,
}

impl BlobClient {
    fn new(origin: String, key: &str, write: bool) -> anyhow::Result<Self> {
        let uri: Uri = origin.parse().context("invalid blob origin")?;
        if uri.scheme_str() != Some("http")
            || uri.authority().is_none()
            || uri
                .authority()
                .is_some_and(|authority| authority.as_str().contains('@'))
            || uri
                .path_and_query()
                .is_some_and(|path| path.as_str() != "/")
        {
            bail!("blob origin must be an HTTP origin without path or credentials");
        }
        Ok(Self {
            http: HttpClient::builder(TokioExecutor::new())
                .pool_max_idle_per_host(64)
                .build_http(),
            origin: origin.trim_end_matches('/').to_owned(),
            key: HeaderValue::try_from(key).context("invalid blob key header")?,
            write,
        })
    }

    async fn request(&self, method: &str, path: &str, data: Bytes) -> anyhow::Result<Vec<u8>> {
        let request = axum::http::Request::builder()
            .method(method)
            .uri(format!("{}{path}", self.origin))
            .header("host", "blob.isureal.internal")
            .header(KEY_HEADER, self.key.clone())
            .body(Body::from(data))?;
        let work = async {
            let response = self
                .http
                .request(request)
                .await
                .context("blob transport failed")?;
            if !response.status().is_success() {
                bail!("blob request failed with status {}", response.status());
            }
            let data = to_bytes(Body::new(response.into_body()), MAX_BODY).await?;
            Ok::<_, anyhow::Error>(data.to_vec())
        };
        tokio::time::timeout(Duration::from_secs(30), work)
            .await
            .context("blob request timed out")?
    }

    async fn put(&self, id: &str, data: Bytes) -> anyhow::Result<()> {
        if !canonical_id(id) {
            bail!("invalid blob identifier");
        }
        crate::replica::request_stage("blob_put");
        self.request("PUT", &format!("/_internal/blobs/{id}"), data)
            .await?;
        Ok(())
    }

    /// 本体が有るか（HEAD、本体は読まない）。E105：PUT の後、参照を commit する前に、初期化の GC で消えていないことを確かめる。
    /// 200 なら有る、404 なら無い（鍵違い・不正な ID も 404 で、参照を commit しない側に倒す）
    async fn exists(&self, id: &str) -> anyhow::Result<bool> {
        if !canonical_id(id) {
            bail!("invalid blob identifier");
        }
        let request = axum::http::Request::builder()
            .method("HEAD")
            .uri(format!("{}/_internal/blobs/{id}", self.origin))
            .header("host", "blob.isureal.internal")
            .header(KEY_HEADER, self.key.clone())
            .body(Body::empty())?;
        let work = async {
            let response = self
                .http
                .request(request)
                .await
                .context("blob transport failed")?;
            match response.status() {
                StatusCode::OK => Ok(true),
                StatusCode::NOT_FOUND => Ok(false),
                status => bail!("blob request failed with status {status}"),
            }
        };
        tokio::time::timeout(Duration::from_secs(30), work)
            .await
            .context("blob request timed out")?
    }

    // A matching nonce proves that the blob service has not collected bodies
    // since the edge took it, before its durable PUT. The caller holds LOCK_ID
    // shared until its reference commits; this is not an existence assertion.
    async fn accepts_gc_nonce(&self, nonce: &str) -> bool {
        if !canonical_id(nonce) {
            return false;
        }
        self.request("HEAD", &format!("/_internal/blob-gc/{nonce}"), Bytes::new())
            .await
            .is_ok()
    }

    async fn get(&self, id: &str) -> anyhow::Result<Vec<u8>> {
        if !canonical_id(id) {
            bail!("invalid blob identifier");
        }
        self.request("GET", &format!("/_internal/blobs/{id}"), Bytes::new())
            .await
    }
}

/// EB：blob と同じ形の別の origin（asia2 への後送・受け口からの読み出し）。鍵は `ISUREAL_BLOB_KEY`
pub(crate) struct RemoteBlob(BlobClient);

impl RemoteBlob {
    pub(crate) fn new(origin: &str, write: bool) -> anyhow::Result<Self> {
        BlobClient::new(origin.to_owned(), &configured_key()?, write).map(Self)
    }

    pub(crate) async fn put(&self, id: &str, data: Bytes) -> anyhow::Result<()> {
        self.0.put(id, data).await
    }

    pub(crate) async fn get(&self, id: &str) -> anyhow::Result<Vec<u8>> {
        self.0.get(id).await
    }

    pub(crate) async fn exists(&self, id: &str) -> anyhow::Result<bool> {
        self.0.exists(id).await
    }
}

/// EB：受け口が本体を返すときの鍵の確認（blob サービスと同じ鍵・同じ比較）
pub(crate) fn authorized_key(headers: &axum::http::HeaderMap) -> bool {
    static KEY: LazyLock<Option<String>> = LazyLock::new(|| configured_key().ok());
    KEY.as_deref().is_some_and(|key| {
        headers
            .get(KEY_HEADER)
            .is_some_and(|given| bool::from(key.as_bytes().ct_eq(given.as_bytes())))
    })
}

/// asia2 に無ければ受け口（EB の後送前）から取る
async fn get_or_edge(client: &BlobClient, id: &str) -> anyhow::Result<Vec<u8>> {
    match client.get(id).await {
        Ok(data) => Ok(data),
        Err(err) => match crate::edge_body::fetch(id).await {
            Some(data) => Ok(data),
            // 受け口が後送を終えて消した直後なら asia2 に有る
            None => client.get(id).await.map_err(|_| err),
        },
    }
}

static CLIENT: LazyLock<Option<Arc<BlobClient>>> = LazyLock::new(|| {
    let write = std::env::var("ISUREAL_BLOB_WRITE").is_ok_and(|value| value == "1");
    match std::env::var("ISUREAL_BLOB_URL")
        .ok()
        .filter(|url| !url.is_empty())
    {
        Some(url) => Some(Arc::new(
            BlobClient::new(url, &configured_key().expect("blob client key"), write)
                .expect("blob client configuration"),
        )),
        None => {
            assert!(!write, "ISUREAL_BLOB_WRITE requires a blob origin");
            None
        }
    }
});

async fn insert_with(
    connection: &mut PgConnection,
    id: &str,
    owner: &str,
    data: Bytes,
    client: Option<&BlobClient>,
) -> Result<(), Error> {
    let external = client.is_some_and(|client| client.write);
    if let Some(client) = client.filter(|client| client.write) {
        // Held until metadata commits, so initialization GC cannot remove an in-flight body.
        sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
            .bind(LOCK_ID)
            .execute(&mut *connection)
            .await?;
        client.put(id, data.clone()).await?;
    }
    insert_row(
        connection,
        id,
        owner,
        if external { &[] } else { &data },
        external,
    )
    .await
}

/// image_objects の行（本体を外に置くときは data が空で blob_external=true）
async fn insert_row(
    connection: &mut PgConnection,
    id: &str,
    owner: &str,
    data: &[u8],
    external: bool,
) -> Result<(), Error> {
    sqlx::query("INSERT INTO image_objects(id,owner_user_id,data,media_type,blob_external) VALUES($1,$2,$3,'image/jpeg',$4)")
        .bind(id).bind(owner).bind(data).bind(external)
        .execute(connection).await?;
    Ok(())
}

pub async fn insert(
    connection: &mut PgConnection,
    id: &str,
    owner: &str,
    data: Bytes,
) -> Result<(), Error> {
    insert_with(connection, id, owner, data, CLIENT.as_deref()).await
}

/// E31's image transaction stays separate from the posting-window transaction.
/// architect（P-image-write-pool）：画像本体の INSERT（1件約515KB）は WAL の書き出しを待って0.5〜3秒かかり、
/// その間地域のプールの接続を握る。#51042 の P-phase2 で `pool_asia` は4日目以降の全秒で空き0、投稿の tx の98%が
/// 接続の取得待ちだった（commit は15〜48ms）。`ISUREAL_IMAGE_WRITE_DB_CONNS`（既定0）が正なら、本体の INSERT だけを
/// 専用のプールで行い、地域のプールを短い問い合わせに残す。WAL は直列なので、同時の INSERT を絞っても書ける量は減らない。
/// E508：欧米の待受は `ISUREAL_IMAGE_WRITE_DB_CONNS_EDGE` の別のプール（`crate::server::SidePools`）
static IMAGE_WRITE_DB: crate::server::SidePools =
    crate::server::SidePools::new("ISUREAL_IMAGE_WRITE_DB_CONNS", "image_write");

pub async fn insert_standalone(
    db: &PgPool,
    region: &str,
    id: &str,
    owner: &str,
    data: Bytes,
) -> Result<(), Error> {
    let pool = IMAGE_WRITE_DB.pick(db, region);
    if let Some((batcher, client)) = ref_batcher(pool, region) {
        return insert_batched(batcher, client, id, owner, data).await;
    }
    insert_standalone_with(pool, id, owner, data, CLIENT.as_deref()).await
}

/// E510（E507 の最終日の asia1：image_write の 42 本が空き 0 のまま取得待ち 2.0〜4.3 秒、参照の INSERT＋commit が 0.34〜0.51 秒）：
/// 本体を外に置くとき、参照の INSERT を少数の担い手がまとめて 1 つのトランザクション（共有ロック → 必要なら HEAD →
/// 複数行の INSERT → commit）で書き、commit の後にそれぞれへ返す。返す前に commit するので耐久性は 1 件ずつと同じ。
/// `ISUREAL_IMAGE_REF_BATCH_WORKERS`（既定 0＝従来どおり 1 件ずつ）。asia と欧米の待受（E508 の別のプール）で別の担い手
const REF_BATCH_MAX: usize = 64;

struct RefJob {
    id: String,
    owner: String,
    gc: GcWitness,
    reply: tokio::sync::oneshot::Sender<Result<(), String>>,
}

struct RefBatcher {
    jobs: tokio::sync::mpsc::UnboundedSender<RefJob>,
}

impl RefBatcher {
    fn start(pool: PgPool, client: &'static BlobClient, workers: usize) -> Self {
        let (jobs, receiver) = tokio::sync::mpsc::unbounded_channel::<RefJob>();
        let receiver = Arc::new(tokio::sync::Mutex::new(receiver));
        for _ in 0..workers {
            let (pool, receiver) = (pool.clone(), receiver.clone());
            tokio::spawn(async move {
                loop {
                    let mut batch = Vec::new();
                    {
                        let mut receiver = receiver.lock().await;
                        let Some(first) = receiver.recv().await else {
                            return;
                        };
                        batch.push(first);
                        while batch.len() < REF_BATCH_MAX
                            && let Ok(job) = receiver.try_recv()
                        {
                            batch.push(job);
                        }
                    }
                    commit_refs(&pool, client, batch).await;
                }
            });
        }
        Self { jobs }
    }
}

fn ref_batcher(pool: &PgPool, region: &str) -> Option<(&'static RefBatcher, &'static BlobClient)> {
    static WORKERS: LazyLock<usize> = LazyLock::new(|| {
        std::env::var("ISUREAL_IMAGE_REF_BATCH_WORKERS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(0)
    });
    static ASIA: std::sync::OnceLock<RefBatcher> = std::sync::OnceLock::new();
    static EDGE: std::sync::OnceLock<RefBatcher> = std::sync::OnceLock::new();
    if *WORKERS == 0 {
        return None;
    }
    let client: &'static BlobClient = CLIENT.as_deref().filter(|client| client.write)?;
    // E538：欧米の待受の担い手の本数は `ISUREAL_IMAGE_REF_BATCH_WORKERS_EDGE`（未設定なら asia と同じ）
    static EDGE_WORKERS: LazyLock<usize> = LazyLock::new(|| {
        std::env::var("ISUREAL_IMAGE_REF_BATCH_WORKERS_EDGE")
            .ok()
            .and_then(|value| value.parse().ok())
            .filter(|workers| *workers > 0)
            .unwrap_or(*WORKERS)
    });
    let (cell, workers) = if region == "asia" {
        (&ASIA, *WORKERS)
    } else {
        (&EDGE, *EDGE_WORKERS)
    };
    Some((
        cell.get_or_init(|| RefBatcher::start(pool.clone(), client, workers)),
        client,
    ))
}

async fn insert_batched(
    batcher: &RefBatcher,
    client: &BlobClient,
    id: &str,
    owner: &str,
    data: Bytes,
) -> Result<(), Error> {
    put_and_enqueue(batcher, client, id, owner, data)
        .await?
        .wait()
        .await
}

/// E540：本体の PUT は済み、参照の commit を担い手に頼んだ状態。`wait` で commit（または失敗）を待つ
pub struct PendingRef {
    done: tokio::sync::oneshot::Receiver<Result<(), String>>,
    started: std::time::Instant,
}

impl PendingRef {
    pub async fn wait(self) -> Result<(), Error> {
        let result = self
            .done
            .await
            .map_err(|_| anyhow::anyhow!("image reference batch was dropped"))?;
        crate::phase::POST_BLOB_ACQUIRE.since(self.started);
        result.map_err(|message| anyhow::anyhow!(message).into())
    }
}

async fn put_and_enqueue(
    batcher: &RefBatcher,
    client: &BlobClient,
    id: &str,
    owner: &str,
    data: Bytes,
) -> Result<PendingRef, Error> {
    let gc = GcWitness::before_put();
    let started = std::time::Instant::now();
    client.put(id, data).await?;
    crate::phase::POST_BLOB_PUT.since(started);
    let (reply, done) = tokio::sync::oneshot::channel();
    crate::replica::request_stage("blob_ref_enqueue");
    batcher
        .jobs
        .send(RefJob {
            id: id.to_owned(),
            owner: owner.to_owned(),
            gc,
            reply,
        })
        .map_err(|_| anyhow::anyhow!("image reference batcher stopped"))?;
    Ok(PendingRef {
        done,
        started: std::time::Instant::now(),
    })
}

/// E540（投稿の参照の commit と投稿のトランザクションを並べる）：本体を PUT してから参照の commit を担い手に頼み、
/// 待たずに返す。まとめ書きが無効なら None（呼び出し側は従来の `insert_standalone`）。本体は返す前に書き終えているので、
/// 投稿が先に commit されても画像の本体は読める
pub async fn put_and_enqueue_ref(
    db: &PgPool,
    region: &str,
    id: &str,
    owner: &str,
    data: Bytes,
) -> Result<Option<PendingRef>, Error> {
    let pool = IMAGE_WRITE_DB.pick(db, region);
    let Some((batcher, client)) = ref_batcher(pool, region) else {
        return Ok(None);
    };
    put_and_enqueue(batcher, client, id, owner, data)
        .await
        .map(Some)
}

/// まとめた参照を 1 つのトランザクションで書く。HEAD で本体が無かったものだけ個別に失敗させ、DB の失敗は全部を失敗にする
async fn commit_refs(pool: &PgPool, client: &BlobClient, batch: Vec<RefJob>) {
    let started = std::time::Instant::now();
    let mut accepted: Vec<RefJob> = Vec::with_capacity(batch.len());
    let outcome: Result<(), Error> = async {
        let mut tx = pool.begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
            .bind(LOCK_ID)
            .execute(&mut *tx)
            .await?;
        for job in batch {
            // E505 と同じ：GC が PUT から共有ロックまでの間に動けなかったなら HEAD を省く
            if job.gc.untouched() || client.exists(&job.id).await? {
                accepted.push(job);
            } else {
                let _ = job.reply.send(Err(
                    "blob body was collected before its reference committed".to_owned(),
                ));
            }
        }
        if accepted.is_empty() {
            return Ok(());
        }
        let ids: Vec<&str> = accepted.iter().map(|job| job.id.as_str()).collect();
        let owners: Vec<&str> = accepted.iter().map(|job| job.owner.as_str()).collect();
        sqlx::query(
            "INSERT INTO image_objects(id,owner_user_id,data,media_type,blob_external) \
             SELECT id, owner, ''::bytea, 'image/jpeg', true FROM unnest($1::text[], $2::text[]) AS t(id, owner)",
        )
        .bind(&ids)
        .bind(&owners)
        .execute(&mut *tx)
        .await?;
        tx.commit().await?;
        Ok(())
    }
    .await;
    crate::phase::POST_BLOB_INSERT_COMMIT.since(started);
    let outcome = outcome.map_err(|err| format!("{err:?}"));
    for job in accepted {
        let _ = job.reply.send(outcome.clone());
    }
}

/// 延長戦 (9)：投稿の画像の参照を投稿と同じトランザクションに入れる（`ISUREAL_POST_IMAGE_SAME_TX=1`、本体を外に置くときだけ）。
/// 書込プールの接続の取得と commit（WAL の同期）が投稿ごとに 1 回ずつ減る。
pub(crate) fn same_tx_enabled() -> bool {
    static ENABLED: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var("ISUREAL_POST_IMAGE_SAME_TX").as_deref() == Ok("1")
    });
    *ENABLED && CLIENT.as_deref().is_some_and(|client| client.write)
}

/// (9)：本体を PG 接続の外で書く（同期済みで 201）。参照は `insert_ref_in` で呼び出し側のトランザクションに入れる
pub(crate) async fn put_body(id: &str, data: Bytes) -> Result<(), Error> {
    let client = CLIENT
        .as_deref()
        .filter(|client| client.write)
        .ok_or_else(|| anyhow::anyhow!("blob store is not writable"))?;
    let started = std::time::Instant::now();
    client.put(id, data).await?;
    crate::phase::POST_BLOB_PUT.since(started);
    Ok(())
}

/// (9)：呼び出し側のトランザクションで、共有ロック → HEAD で本体が有ることを確かめる → 参照の INSERT（`insert_standalone_with` の
/// 後半と同じ順。共有ロックは xact 単位なので commit・rollback まで初期化の GC を待たせる）
pub(crate) async fn insert_ref_in(
    connection: &mut PgConnection,
    id: &str,
    owner: &str,
) -> Result<(), Error> {
    let client = CLIENT
        .as_deref()
        .filter(|client| client.write)
        .ok_or_else(|| anyhow::anyhow!("blob store is not writable"))?;
    let started = std::time::Instant::now();
    sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
        .bind(LOCK_ID)
        .execute(&mut *connection)
        .await?;
    let present = client.exists(id).await?;
    crate::phase::POST_BLOB_HEAD.since(started);
    if !present {
        return Err(
            anyhow::anyhow!("blob body was collected before its reference committed").into(),
        );
    }
    insert_row(connection, id, owner, &[], true).await
}

/// EB：受け口の再起動は参照の commit 前にも本体を後送する。要求が持ち主に届く前に GC が終わった場合もあるため、
/// 持ち主で採った GcWitness だけでは HEAD を省けない。共有ロック中にどちらかの保存先を確かめ、commit まで GC を防ぐ。
pub(crate) async fn insert_ref_deferred(
    db: &PgPool,
    region: &str,
    id: &str,
    owner: &str,
    gc_nonce: Option<&str>,
) -> Result<(), Error> {
    let client = CLIENT.as_deref().filter(|client| client.write)
        .ok_or_else(|| anyhow::anyhow!("blob store is not writable"))?;
    if let Some(nonce) = gc_nonce.filter(|_| *crate::edge_body::GC_PROOF) {
        let mut tx = IMAGE_WRITE_DB.pick(db, region).begin().await?;
        sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
            .bind(LOCK_ID)
            .execute(&mut *tx)
            .await?;
        let started = std::time::Instant::now();
        let unchanged = client.accepts_gc_nonce(nonce).await;
        crate::phase::POST_BLOB_GC_PROOF.since(started);
        if !unchanged {
            crate::phase::POST_BLOB_GC_FALLBACK.record(Duration::ZERO);
            let started = std::time::Instant::now();
            let present = deferred_body_present(client, id).await;
            crate::phase::POST_BLOB_HEAD.since(started);
            if !present {
                return Err(anyhow::anyhow!("deferred blob body is missing or unavailable").into());
            }
        }
        insert_row(&mut tx, id, owner, &[], true).await?;
        tx.commit().await?;
        return Ok(());
    }
    if *DEFERRED_PREHEAD {
        return insert_ref_deferred_prehead(db, region, client, id, owner).await;
    }
    let mut tx = IMAGE_WRITE_DB.pick(db, region).begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
        .bind(LOCK_ID)
        .execute(&mut *tx)
        .await?;
    let started = std::time::Instant::now();
    let present = deferred_body_present(client, id).await;
    crate::phase::POST_BLOB_HEAD.since(started);
    if !present {
        return Err(anyhow::anyhow!("deferred blob body is missing or unavailable").into());
    }
    insert_row(&mut tx, id, owner, &[], true).await?;
    tx.commit().await?;
    Ok(())
}

/// EB3（investigator、E798 #53430：EB2 でも受け口の後送は asia1 の到着に間に合わず、共有ロックの中の HEAD が受け口への WAN の
/// 往復で平均 127ms、その間は書込プールの接続を握っていた）：`ISUREAL_EDGE_BODY_PREHEAD=1` なら、HEAD を接続の取得と並べて
/// ロックの前に済ませる。HEAD の前に GcWitness を採り、共有ロックの後に GC が始まっていなければ（E505 と同じ条件）、HEAD で
/// 有った本体は消えていない（受け口の写しは asia2 の 201 の後にだけ消え、asia2 の本体を消せるのはこのプロセスが頼む GC だけ）。
/// 無かった・GC が動いた・状態が不明のときは、従来どおりロックの中で確かめ直す。撤回は行を外して deploy unit
static DEFERRED_PREHEAD: LazyLock<bool> =
    LazyLock::new(|| std::env::var("ISUREAL_EDGE_BODY_PREHEAD").as_deref() == Ok("1"));

async fn insert_ref_deferred_prehead(
    db: &PgPool,
    region: &str,
    client: &BlobClient,
    id: &str,
    owner: &str,
) -> Result<(), Error> {
    let gc = GcWitness::before_put();
    let head = async {
        let started = std::time::Instant::now();
        let present = deferred_body_present(client, id).await;
        crate::phase::POST_BLOB_HEAD.since(started);
        present
    };
    let (seen, tx) = tokio::join!(head, IMAGE_WRITE_DB.pick(db, region).begin());
    let mut tx = tx?;
    sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
        .bind(LOCK_ID)
        .execute(&mut *tx)
        .await?;
    let present = (seen && gc.untouched()) || {
        let started = std::time::Instant::now();
        let present = deferred_body_present(client, id).await;
        crate::phase::POST_BLOB_HEAD.since(started);
        present
    };
    if !present {
        return Err(anyhow::anyhow!("deferred blob body is missing or unavailable").into());
    }
    insert_row(&mut tx, id, owner, &[], true).await?;
    tx.commit().await?;
    Ok(())
}

async fn deferred_body_present(client: &BlobClient, id: &str) -> bool {
    let started = std::time::Instant::now();
    let primary = client.exists(id).await.unwrap_or(false);
    crate::phase::POST_BLOB_HEAD_PRIMARY.since(started);
    if primary {
        return true;
    }
    let started = std::time::Instant::now();
    let edge = crate::edge_body::exists(id).await;
    crate::phase::POST_BLOB_HEAD_EDGE.since(started);
    if edge {
        return true;
    }
    // The edge can finish PUT and remove its copy between the two HEADs.
    let started = std::time::Instant::now();
    let primary = client.exists(id).await.unwrap_or(false);
    crate::phase::POST_BLOB_HEAD_PRIMARY.since(started);
    primary
}

/// (9)：同じトランザクションで決まらなかったときの従来の経路（書込プールで参照だけを入れる。本体は PUT 済み）
pub(crate) async fn insert_ref_standalone(
    db: &PgPool,
    region: &str,
    id: &str,
    owner: &str,
) -> Result<(), Error> {
    let started = std::time::Instant::now();
    let mut tx = IMAGE_WRITE_DB.pick(db, region).begin().await?;
    crate::phase::POST_BLOB_ACQUIRE.since(started);
    insert_ref_in(&mut tx, id, owner).await?;
    tx.commit().await?;
    Ok(())
}

/// E105（main 依頼）：blobs.dat のまとめ同期を待つ PUT を PG 接続の外で済ませ、書込プールの接続は参照の INSERT の間だけ握る。
/// E100〜E103 では `insert_with` が接続と共有ロックを握ったまま PUT していたので、4日目窓で `pool_image_write` の空きが 0、
/// post_blob が 2.1〜2.9 秒（E99 0.84 秒）だった。
///
/// 順序：PUT（同期済みで 201）→ 接続を取って共有ロック → HEAD で本体がまだ有ることを確かめる → 参照の INSERT → commit。
/// PUT と共有ロックの間に初期化の GC（排他ロック）が走ると、参照の無い本体は消える。そのときだけ HEAD が 404 になり、
/// 参照を commit せず Err（500）にする。共有ロックを取ってからは GC が待つので、HEAD で有った本体は commit まで消えない。
async fn insert_standalone_with(
    db: &PgPool,
    id: &str,
    owner: &str,
    data: Bytes,
    client: Option<&BlobClient>,
) -> Result<(), Error> {
    let Some(client) = client.filter(|client| client.write) else {
        return insert_with(&mut *db.acquire().await?, id, owner, data, client).await;
    };
    // E110（main 依頼1）：段階ごとの時間を phase に記録する（post_blob は呼び出し側で合計のまま）
    let gc = GcWitness::before_put();
    let started = std::time::Instant::now();
    client.put(id, data).await?;
    crate::phase::POST_BLOB_PUT.since(started);
    let started = std::time::Instant::now();
    let mut tx = db.begin().await?;
    crate::phase::POST_BLOB_ACQUIRE.since(started);
    let started = std::time::Instant::now();
    sqlx::query("SELECT pg_advisory_xact_lock_shared($1)")
        .bind(LOCK_ID)
        .execute(&mut *tx)
        .await?;
    // E505：GC が PUT から共有ロックまでの間に動けなかったなら HEAD（asia2 への往復）を省く
    let present = gc.untouched() || client.exists(id).await?;
    crate::phase::POST_BLOB_HEAD.since(started);
    if !present {
        return Err(
            anyhow::anyhow!("blob body was collected before its reference committed").into(),
        );
    }
    let started = std::time::Instant::now();
    insert_row(&mut tx, id, owner, &[], true).await?;
    tx.commit().await?;
    crate::phase::POST_BLOB_INSERT_COMMIT.since(started);
    Ok(())
}

pub async fn resolve(
    db: &PgPool,
    id: &str,
    data: Vec<u8>,
    external: bool,
) -> Result<Vec<u8>, Error> {
    if !external {
        return Ok(data);
    }
    let client = CLIENT
        .as_ref()
        .context("external image client is not configured")?;
    match get_or_edge(client, id).await {
        Ok(data) => Ok(data),
        Err(err) => {
            // A concurrent completed backfill may have made the file collectible.
            let restored: Option<Vec<u8>> = sqlx::query_scalar(
                "SELECT i.data FROM image_directory d \
                 CROSS JOIN LATERAL (SELECT o.data FROM image_objects o \
                   WHERE o.id=d.id AND o.created_at=d.created_at AND o.blob_external=false OFFSET 0) i \
                 WHERE d.id=$1",
            )
            .bind(id)
            .fetch_optional(db)
            .await?;
            restored.ok_or_else(|| err.into())
        }
    }
}

pub struct LoadedBody {
    pub data: Vec<u8>,
    pub external: bool,
}

pub async fn load(db: &PgPool, id: &str) -> Result<Option<LoadedBody>, Error> {
    let row: Option<(Vec<u8>, bool)> = sqlx::query_as(
        "SELECT i.data, i.blob_external FROM image_directory d \
         CROSS JOIN LATERAL (SELECT o.data, o.blob_external FROM image_objects o \
           WHERE o.id=d.id AND o.created_at=d.created_at OFFSET 0) i \
         WHERE d.id=$1",
    )
    .bind(id)
    .fetch_optional(db)
    .await?;
    match row {
        Some((data, external)) => Ok(Some(LoadedBody {
            data: resolve(db, id, data, external).await?,
            external,
        })),
        None => Ok(None),
    }
}

/// 新しい本体を blob サービスに書く構成か（`ISUREAL_BLOB_WRITE=1`）。派生キャッシュの書き分け（image_cache）が使う
pub fn writes_external() -> bool {
    CLIENT.as_ref().is_some_and(|client| client.write)
}

/// 本体を blob サービスから直接読む（SQL を引かない）。構成が無い・無い ID（404）・失敗は None で、呼び出し側は
/// 従来の `load`（SQL→必要なら blob）へ進む。blob 構成では走行中の新しい本体が全てここで当たる
pub async fn fetch_external(id: &str) -> Option<Vec<u8>> {
    let client = CLIENT.as_ref()?;
    get_or_edge(client, id).await.ok()
}

static OWNER_GC_NONCE: Mutex<Option<String>> = Mutex::new(None);

pub(crate) fn gc_nonce_for_replication() -> Option<String> {
    if *crate::edge_body::GC_PROOF {
        OWNER_GC_NONCE.lock().unwrap().clone()
    } else {
        None
    }
}

pub async fn collect_after_initialize() -> Result<(), Error> {
    if let Some(client) = CLIENT.as_ref() {
        *OWNER_GC_NONCE.lock().unwrap() = None;
        GC_STARTS.fetch_add(1, Ordering::SeqCst);
        GC_IN_FLIGHT.fetch_add(1, Ordering::SeqCst);
        match client
            .request("POST", "/_internal/blob-gc", Bytes::new())
            .await
        {
            Ok(data) => {
                GC_IN_FLIGHT.fetch_sub(1, Ordering::SeqCst);
                // Old blob services omit this field. They keep the ordinary
                // HEAD path, as do malformed replies and failed collections.
                let nonce = serde_json::from_slice::<serde_json::Value>(&data).ok()
                    .and_then(|value| value.get("gc_nonce")?.as_str().map(str::to_owned))
                    .filter(|nonce| canonical_id(nonce));
                *OWNER_GC_NONCE.lock().unwrap() = nonce;
            }
            // 失敗・時間切れでは asia2 の GC がまだ動いているかもしれないので、このプロセスでは HEAD を省かない
            Err(err) => {
                GC_UNKNOWN.store(true, Ordering::SeqCst);
                return Err(err.into());
            }
        }
    }
    Ok(())
}

/// E505（E502 の投稿の山：HEAD 平均 26〜773ms を image_write の接続を握ったまま待つ）：blob の GC を頼むのはこのプロセスの
/// `collect_after_initialize` だけ（asia2 の blob サービスは自分では GC しない）。PUT の前に GC が動いておらず、共有ロックを
/// 取るまでに新しい GC も始まっていなければ、PUT した本体は消えていないので HEAD を省く。共有ロックの後に始まる GC は
/// commit まで排他ロックで待つ（`blob_gc`）
static GC_STARTS: AtomicU64 = AtomicU64::new(0);
static GC_IN_FLIGHT: AtomicU64 = AtomicU64::new(0);
static GC_UNKNOWN: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
struct GcWitness {
    starts: u64,
    idle: bool,
}

impl GcWitness {
    /// PUT の前に読む
    fn before_put() -> Self {
        let starts = GC_STARTS.load(Ordering::SeqCst);
        let idle = GC_IN_FLIGHT.load(Ordering::SeqCst) == 0 && !GC_UNKNOWN.load(Ordering::SeqCst);
        Self { starts, idle }
    }

    /// 共有ロックを取った後に読む。true なら PUT から今まで GC が本体を消せた時は無い
    fn untouched(self) -> bool {
        self.idle && GC_STARTS.load(Ordering::SeqCst) == self.starts
    }
}

pub(crate) fn store_durable(directory: &Path, id: &str, data: &[u8]) -> anyhow::Result<()> {
    if !canonical_id(id) {
        bail!("invalid blob identifier");
    }
    fs::create_dir_all(directory)?;
    // The configured parent exists already (webapp). Persist the new store entry too.
    if let Some(parent) = directory.parent() {
        File::open(parent)?.sync_all()?;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(directory, fs::Permissions::from_mode(0o700))?;
    }
    let temporary = directory.join(format!(".upload-{}.tmp", Uuid::new_v4()));
    let target = directory.join(id);
    let result = (|| {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(data)?;
        file.sync_all()?;
        drop(file);
        // No overwrite: retries are idempotent, a different body for one ID is rejected.
        match fs::hard_link(&temporary, &target) {
            Ok(()) => {}
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => {
                if fs::read(&target)? != data {
                    bail!("blob identifier already has different contents");
                }
            }
            Err(err) => return Err(err.into()),
        }
        fs::remove_file(&temporary)?;
        File::open(directory)?.sync_all()?;
        Ok::<_, anyhow::Error>(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

struct BlobService {
    directory: PathBuf,
    key: String,
    dsn: String,
    /// blobs.dat（追記＋グループコミット）。読み出しは常にここ→旧形式の個別ファイルの順。
    append: Option<Arc<append::AppendStore>>,
    /// 新しい本体を blobs.dat に書くか。`ISUREAL_BLOB_APPEND=0` なら false で、従来の個別ファイル（store_durable）に書く。
    /// false でも blobs.dat は読み続ける（既に追記した本体を読めなくしない撤回）。
    append_write: bool,
    gc: ServiceGc,
}

// Owned by the process which actually deletes bodies, not by the HTTP owner
// requesting collection. A restarted service never accepts its predecessor's
// nonce, including after append recovery has discarded an incomplete tail.
struct ServiceGc {
    serial: tokio::sync::Mutex<()>,
    nonce: Mutex<Option<String>>,
}

impl Default for ServiceGc {
    fn default() -> Self {
        Self {
            serial: tokio::sync::Mutex::new(()),
            nonce: Mutex::new(Some(Uuid::new_v4().to_string())),
        }
    }
}

impl BlobService {
    fn authorized(&self, request: &Request) -> bool {
        request
            .headers()
            .get(KEY_HEADER)
            .is_some_and(|key| bool::from(self.key.as_bytes().ct_eq(key.as_bytes())))
    }
}

async fn blob_object(
    State(service): State<Arc<BlobService>>,
    UrlPath(id): UrlPath<String>,
    request: Request,
) -> Result<Response, Error> {
    if !service.authorized(&request) || !canonical_id(&id) {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    match request.method().as_str() {
        "GET" => {
            if let Some(store) = service.append.clone() {
                let uuid = Uuid::parse_str(&id).map_err(anyhow::Error::from)?;
                let found = tokio::task::spawn_blocking(move || store.get(&uuid))
                    .await
                    .map_err(anyhow::Error::from)??;
                if let Some(data) = found {
                    return crate::response::blob(StatusCode::OK, "image/jpeg", data);
                }
            }
            // 旧形式（1枚ごとの個別ファイル）との混在読み
            match tokio::fs::read(service.directory.join(&id)).await {
                Ok(data) => crate::response::blob(StatusCode::OK, "image/jpeg", data),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    Ok(StatusCode::NOT_FOUND.into_response())
                }
                Err(err) => Err(err.into()),
            }
        }
        "HEAD" => {
            // E105：本体の有無だけ（索引→旧形式の個別ファイル。本体は読まない）。app が PUT の後・参照の commit 前に、
            // 初期化の GC で消えていないことを確かめる。axum の get() は HEAD も同じハンドラーへ渡し、応答の本体を外す
            let uuid = Uuid::parse_str(&id).map_err(anyhow::Error::from)?;
            if service
                .append
                .as_ref()
                .is_some_and(|store| store.contains(&uuid))
            {
                return Ok(StatusCode::OK.into_response());
            }
            match tokio::fs::metadata(service.directory.join(&id)).await {
                Ok(metadata) if metadata.is_file() => Ok(StatusCode::OK.into_response()),
                Ok(_) => Ok(StatusCode::NOT_FOUND.into_response()),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                    Ok(StatusCode::NOT_FOUND.into_response())
                }
                Err(err) => Err(err.into()),
            }
        }
        "PUT" => {
            let data = to_bytes(request.into_body(), MAX_BODY)
                .await
                .map_err(anyhow::Error::from)?;
            let uuid = Uuid::parse_str(&id).map_err(anyhow::Error::from)?;
            match service.append.as_ref() {
                // 同期済みになってから 201。同期失敗・使用不能・旧形式の同じ ID に違う本体なら Err＝500 で、
                // app は参照を commit しない
                Some(store) if service.append_write => store.put(uuid, data).await?,
                append => {
                    // 旧形式で書くときも、blobs.dat に同じ ID があればその内容を正とする（同じなら成功、違えば拒否）
                    if let Some(store) = append.cloned() {
                        let existing = tokio::task::spawn_blocking(move || store.get(&uuid))
                            .await
                            .map_err(anyhow::Error::from)??;
                        match existing {
                            Some(existing) if existing == data => {
                                return Ok(StatusCode::CREATED.into_response());
                            }
                            Some(_) => {
                                return Err(anyhow::anyhow!(
                                    "blob identifier already has different contents"
                                )
                                .into());
                            }
                            None => {}
                        }
                    }
                    let directory = service.directory.clone();
                    tokio::task::spawn_blocking(move || store_durable(&directory, &id, &data))
                        .await
                        .map_err(anyhow::Error::from)??;
                }
            }
            Ok(StatusCode::CREATED.into_response())
        }
        _ => Ok(StatusCode::METHOD_NOT_ALLOWED.into_response()),
    }
}

fn collect_files(directory: &Path, live: &HashSet<String>) -> anyhow::Result<usize> {
    let files = match fs::read_dir(directory) {
        Ok(files) => files,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(0),
        Err(err) => return Err(err.into()),
    };
    let mut removed = 0;
    for file in files {
        let file = file?;
        if !file.file_type()?.is_file() {
            continue;
        }
        let name = file.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let temporary = name
            .strip_prefix(".upload-")
            .and_then(|name| name.strip_suffix(".tmp"))
            .is_some_and(canonical_id);
        if temporary || canonical_id(name) && !live.contains(name) {
            fs::remove_file(file.path())?;
            removed += 1;
        }
    }
    File::open(directory)?.sync_all()?;
    Ok(removed)
}

async fn blob_gc(
    State(service): State<Arc<BlobService>>,
    request: Request,
) -> Result<Response, Error> {
    if !service.authorized(&request) {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    // Keep the serialization guard and DB connection alive until the blocking
    // file deletion finishes, even if the requesting owner disconnects.
    tokio::spawn(collect_service(service)).await.map_err(anyhow::Error::from)?
}

async fn blob_gc_matches(
    State(service): State<Arc<BlobService>>,
    UrlPath(nonce): UrlPath<String>,
    request: Request,
) -> Response {
    if service.authorized(&request)
        && canonical_id(&nonce)
        && service.gc.nonce.lock().unwrap().as_deref() == Some(nonce.as_str())
    {
        StatusCode::NO_CONTENT.into_response()
    } else {
        StatusCode::NOT_FOUND.into_response()
    }
}

async fn collect_service(service: Arc<BlobService>) -> Result<Response, Error> {
    let _serial = service.gc.serial.lock().await;
    // Invalidate before any deletion, including a GC from a delayed request of
    // an old owner. Errors leave None; another completed GC can restore proof.
    *service.gc.nonce.lock().unwrap() = None;
    let mut connection = PgConnection::connect(&service.dsn).await?;
    let mut tx = connection.begin().await?;
    sqlx::query("SELECT pg_advisory_xact_lock($1)")
        .bind(LOCK_ID)
        .execute(&mut *tx)
        .await?;
    let live: Vec<String> =
        sqlx::query_scalar("SELECT id FROM image_objects WHERE blob_external=true")
            .fetch_all(&mut *tx)
            .await?;
    let directory = service.directory.clone();
    let live: HashSet<_> = live.into_iter().collect();
    let store = service.append.clone();
    // 排他の勧告ロックの下なので、参照の commit 待ちの PUT は無い
    let (removed, referenced, truncated, status) = tokio::task::spawn_blocking(move || {
        let removed = collect_files(&directory, &live)?;
        let (referenced, truncated, status) = match store {
            Some(store) => {
                let (referenced, truncated) = store.collect(&live)?;
                (referenced, truncated, Some(store.status()))
            }
            None => (0, false, None),
        };
        Ok::<_, anyhow::Error>((removed, referenced, truncated, status))
    })
    .await
    .map_err(anyhow::Error::from)??;
    tx.commit().await?;
    connection.close().await?;
    let nonce = Uuid::new_v4().to_string();
    *service.gc.nonce.lock().unwrap() = Some(nonce.clone());
    crate::response::json(
        StatusCode::OK,
        serde_json::json!({
            "removed": removed,
            "append_referenced": referenced,
            "append_truncated": truncated,
            // (記録数, blobs.dat の大きさ, データ同期の回数, 同期失敗で使用不能か)
            "append_status": status,
            "gc_nonce": nonce,
        }),
    )
}

/// A2：asia2 に置いた images.pack の本体を asia1 へ返す（認可・署名・guard のログは asia1 の画像 API に残す）
const PACK_BATCH_MAX_IDS: usize = 512;
const PACK_BATCH_MAX_BYTES: u64 = 32 * 1024 * 1024;
const PACK_BATCH_MAX_REQUEST: usize = 64 * 1024;
const PACK_BATCH_MISSING: u32 = u32::MAX;

// 受け口は自分の pack だけを読む（asia1 側の read が asia2 へ回す分割に入っても、ここから再び外へ出さない）
async fn pack_read_local(id: &str) -> Option<Bytes> {
    crate::image_pack::read_local(id).await
}

async fn pack_read_many_local(ids: &[&str]) -> Vec<Option<Bytes>> {
    crate::image_pack::read_many_local(ids).await
}

async fn pack_object(
    State(service): State<Arc<BlobService>>,
    UrlPath(id): UrlPath<String>,
    request: Request,
) -> Result<Response, Error> {
    if !service.authorized(&request) || !canonical_id(&id) {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    match pack_read_local(&id).await {
        Some(data) => crate::response::blob_bytes(StatusCode::OK, "image/jpeg", data),
        None => Ok(StatusCode::NOT_FOUND.into_response()),
    }
}

/// 要求：ID の JSON 文字列配列（最大 512 件、pack に有る分の合計 32MiB まで）。
/// 応答：入力の順に「u32 BE の長さ＋本文」。無い・無効・読めない ID は長さ u32::MAX で本文なし
async fn pack_batch(
    State(service): State<Arc<BlobService>>,
    request: Request,
) -> Result<Response, Error> {
    if !service.authorized(&request) {
        return Ok(StatusCode::NOT_FOUND.into_response());
    }
    let Ok(body) = to_bytes(request.into_body(), PACK_BATCH_MAX_REQUEST).await else {
        return Ok(StatusCode::PAYLOAD_TOO_LARGE.into_response());
    };
    let Ok(ids) = serde_json::from_slice::<Vec<String>>(&body) else {
        return Ok(StatusCode::BAD_REQUEST.into_response());
    };
    if ids.len() > PACK_BATCH_MAX_IDS {
        return Ok(StatusCode::PAYLOAD_TOO_LARGE.into_response());
    }
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    if crate::image_pack::known_len(&ids) > PACK_BATCH_MAX_BYTES {
        return Ok(StatusCode::PAYLOAD_TOO_LARGE.into_response());
    }
    let bodies = pack_read_many_local(&ids).await;
    crate::response::blob_bytes(StatusCode::OK, "application/octet-stream", encode_pack_batch(&bodies))
}

fn encode_pack_batch(bodies: &[Option<Bytes>]) -> Bytes {
    let total: usize = bodies.iter().map(|body| 4 + body.as_ref().map_or(0, Bytes::len)).sum();
    let mut out = Vec::with_capacity(total);
    for body in bodies {
        match body.as_ref().filter(|data| data.len() < PACK_BATCH_MISSING as usize) {
            Some(data) => {
                out.extend_from_slice(&(data.len() as u32).to_be_bytes());
                out.extend_from_slice(data);
            }
            None => out.extend_from_slice(&PACK_BATCH_MISSING.to_be_bytes()),
        }
    }
    Bytes::from(out)
}

fn service_router(service: Arc<BlobService>) -> Router {
    Router::new()
        .route("/_internal/blobs/{id}", get(blob_object).put(blob_object))
        .route("/_internal/blob-gc", post(blob_gc))
        .route("/_internal/blob-gc/{nonce}", axum::routing::head(blob_gc_matches))
        .route("/_internal/image-pack/batch", post(pack_batch))
        .route("/_internal/image-pack/{id}", get(pack_object))
        .with_state(service)
}

pub async fn start_service() -> anyhow::Result<()> {
    let config = crate::config_from_env();
    let directory = std::env::var_os("ISUREAL_BLOB_STORE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("../blobstore"));
    // 起動時に blobs.dat を走査して索引を作り、書きかけの末尾を切り詰める。書き込みを旧形式に戻しても読み出しには使う
    let append = {
        let directory = directory.clone();
        Some(
            tokio::task::spawn_blocking(move || append::AppendStore::open(&directory, MAX_BODY))
                .await??,
        )
    };
    let append_write = std::env::var("ISUREAL_BLOB_APPEND").as_deref() != Ok("0");
    let service = Arc::new(BlobService {
        directory,
        key: configured_key()?,
        dsn: config.database_dsn(),
        append,
        append_write,
        gc: ServiceGc::default(),
    });
    let router = service_router(service);
    let listen = std::env::var("ISUREAL_LISTEN").unwrap_or_else(|_| "127.0.0.1:8098".to_owned());
    crate::start(router, &listen).await?;
    Ok(())
}

pub async fn backfill() -> anyhow::Result<()> {
    let client = CLIENT
        .as_ref()
        .context("blob client is required for backfill")?;
    let config = crate::config_from_env();
    let mut connection = PgConnection::connect(&config.database_dsn()).await?;
    let mut count = 0;
    loop {
        let rows:Vec<(String,DateTime<Utc>)>=sqlx::query_as("SELECT id,created_at FROM image_objects WHERE blob_external=true ORDER BY id,created_at LIMIT 32").fetch_all(&mut connection).await?;
        if rows.is_empty() {
            break;
        }
        for (id, created_at) in rows {
            let data = client.get(&id).await?;
            sqlx::query("UPDATE image_objects SET data=$1,blob_external=false WHERE id=$2 AND created_at=$3 AND blob_external=true")
                .bind(data).bind(id).bind(created_at).execute(&mut connection).await?;
            count += 1;
        }
        eprintln!("blob backfill completed rows={count}");
    }
    connection.close().await?;
    eprintln!(
        "blob backfill finished rows={count}; verify external row count is zero before reverting readers"
    );
    Ok(())
}

#[cfg(test)]
mod tests;
