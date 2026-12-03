//! ccarch-N2：重い読み取りを別の tokio ランタイム（nice を上げたスレッド）と別の DB プールで処理し、
//! 通知→投稿→友達フィード検証の鎖と CPU・DB 接続を取り合わないようにする。
//! 処理の中身・SQL・応答は変えず、どのスレッドとどの接続で実行するかだけを変える。

use std::sync::Arc;

use axum::Router;
use axum::extract::{Request, State};
use axum::http::{Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use tower::ServiceExt;

/// 指定したruntime上でfutureを開始し、そこで作るsocket/poolも同じI/O driverへ登録する。
/// 未指定なら従来どおり呼び出し元のruntimeを使う。
pub fn spawn_on<F>(
    runtime: Option<&tokio::runtime::Handle>,
    future: F,
) -> tokio::task::JoinHandle<F::Output>
where
    F: std::future::Future + Send + 'static,
    F::Output: Send + 'static,
{
    match runtime {
        Some(runtime) => runtime.spawn(future),
        None => tokio::spawn(future),
    }
}

/// 重い読み取りを処理するランタイムと、その専用プールを持つルーター
pub struct BulkLane {
    pub handle: tokio::runtime::Handle,
    pub router: Router,
    /// E496：この待受の画像の GET も隔離するか（`images_for_region`）
    pub images: bool,
}

/// E496（main、E487 の最終盤の asia1 の LTSV）：asia の待受は 5 日目の 15 秒で画像の GET 27,467 件・1,650MB、最終日の 12 秒で
/// 10,555 件・749MB を返し、その約 9 割が初期画像（pack）。画像は 1 件 2 点で 1 人あたり期間ごとに 4 回まで、最終日の GP は 20 点。
/// asia1 の CPU が尽きる最終盤に、配点の高い手順（投稿・feed・友達申請）へ CPU を先に回すため、画像の GET を重い読み取りの
/// 実行系（nice を上げたスレッド）で処理する。応答は変えない（遅れるだけ）。
/// `ISUREAL_BULK_IMAGES`（地域のカンマ区切り、例 `asia`。未設定なら従来どおり）
pub fn images_for_region(region: &str) -> bool {
    std::env::var("ISUREAL_BULK_IMAGES")
        .unwrap_or_default()
        .split(',')
        .any(|candidate| candidate.trim() == region)
}

fn is_image_get(method: &Method, path: &str) -> bool {
    method == Method::GET && path.starts_with("/api/images/")
}

/// E509（E507：画像を主の実行系に戻すと asia の 5 日目 1,260→1,417 人・画像の GET 0.103→0.004 秒、最終日の GP は 463→364）：
/// `ISUREAL_BULK_IMAGES_FINAL_ONLY=1` なら、画像の GET を bulk に回すのは最終日（3 地域の期間の開始が揃った日）だけ
fn images_now() -> bool {
    static FINAL_ONLY: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
        std::env::var("ISUREAL_BULK_IMAGES_FINAL_ONLY").as_deref() == Ok("1")
    });
    !*FINAL_ONLY || crate::posting_window_api::final_day_now()
}

/// 隔離の設定。`ISUREAL_BULK_THREADS=0` で無効（従来どおり1ランタイム・1プール）
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BulkSettings {
    pub threads: usize,
    pub db_conns: u32,
    pub nice: i32,
}

impl BulkSettings {
    pub fn from_env(total_conns: u32) -> BulkSettings {
        let var = |name: &str| std::env::var(name).ok();
        let threads = var("ISUREAL_BULK_THREADS")
            .and_then(|value| value.parse().ok())
            .unwrap_or(2);
        let db_conns = var("ISUREAL_BULK_DB_CONNS")
            .and_then(|value| value.parse().ok())
            .unwrap_or(5u32)
            // 鎖の側に最低10本は残す
            .min(total_conns.saturating_sub(10));
        let nice = var("ISUREAL_BULK_NICE")
            .and_then(|value| value.parse().ok())
            .unwrap_or(5);
        if threads == 0 || db_conns == 0 {
            return BulkSettings {
                threads: 0,
                db_conns: 0,
                nice,
            };
        }
        BulkSettings {
            threads,
            db_conns,
            nice,
        }
    }

    pub fn enabled(&self) -> bool {
        self.threads > 0
    }
}

/// 隔離する要求か。いずれも GET で、得点の鎖（通知・期間・投稿・友達フィード・画像・詳細）には含まれない。
pub fn is_bulk(method: &Method, path: &str) -> bool {
    if method != Method::GET {
        return false;
    }
    // ccarch-N10：Memories（1走行約3,200回、平均1.04秒＝利用者の1日から1秒ずつ失う）と、持ち主のメモリで答える検索は
    // 分離側から外す。N6 で鎖の読み取りは DB を使わなくなり、分離の理由（鎖と DB 接続を取り合う）が弱まった。
    // E503（E498 の asia1：incoming-requests は p50 0.90 秒・p90 9.3 秒、欧米の複製は 0.16 秒・0.49 秒）：承認（2 点）の前に
    // 引かれる一覧なので分離側から外し、主の実行系と地域のプールで返す。
    // E529（E527 #52927 FAIL：分離側の 5 本の接続を取れず GET /api/relationships/friends が 4 件タイムアウト）：
    // 友達・フォロー・フォロワー・送信済みの一覧（1 走行で数百件）も分離側から外す。分離側は export と友達の友達の feed だけ
    matches!(path, "/api/me/export" | "/api/feeds/friends-of-friends")
}

/// nice を上げたスレッドで動くランタイムを作る（プロセスの終了まで保持する）
pub fn build_runtime(settings: BulkSettings) -> tokio::runtime::Handle {
    let nice = settings.nice;
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(settings.threads)
        .thread_name("isureal-bulk")
        .on_thread_start(move || lower_thread_priority(nice))
        .enable_all()
        .build()
        .expect("failed to build bulk runtime");
    let runtime: &'static tokio::runtime::Runtime = Box::leak(Box::new(runtime));
    runtime.handle().clone()
}

/// I1（延長戦の追加 2 時間）：優先度を上げたスレッドの小さいランタイム（状態の複製の応答・取り込み専用）。
/// nice を負にするには CAP_SYS_NICE が要る（unit の AmbientCapabilities）。無ければ 0 のまま動く
pub fn build_priority_runtime(
    name: &'static str,
    threads: usize,
    nice: i32,
) -> tokio::runtime::Handle {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(threads)
        .thread_name(name)
        .on_thread_start(move || lower_thread_priority(nice))
        .enable_all()
        .build()
        .expect("failed to build priority runtime");
    let runtime: &'static tokio::runtime::Runtime = Box::leak(Box::new(runtime));
    runtime.handle().clone()
}

#[cfg(target_os = "linux")]
fn lower_thread_priority(nice: i32) {
    // Linux の nice はスレッドごとの属性。呼び出したスレッドだけを下げる（上げるのに権限は要らない）
    unsafe {
        let tid = libc::syscall(libc::SYS_gettid) as libc::id_t;
        libc::setpriority(libc::PRIO_PROCESS, tid, nice);
    }
}

#[cfg(not(target_os = "linux"))]
fn lower_thread_priority(_nice: i32) {}

/// E466（仮説：asia1 で欧米の 4 日目の手順が asia の 5 日目の山と CPU を取り合い、日の 9 秒に収まらない。欧米は得点 1.5 倍）：
/// `ISUREAL_REGION_PRIORITY`（例 `europe,america`、未設定なら無効）に挙げた地域の待受の要求を、nice を下げた
/// （優先度を上げた）実行系で処理する。`ISUREAL_REGION_PRIORITY_NICE`（既定 -3、CFS の重みで約 2 倍）・
/// `ISUREAL_REGION_PRIORITY_THREADS`（既定 2）。負の nice は CAP_SYS_NICE が要る（無ければ 0 のまま動く）。
/// 挙げた地域どうしは 1 つの実行系を共有する。処理の中身・プール・状態は変えず、どのスレッドで動くかだけを変える
pub fn region_priority(region: &str) -> Option<tokio::runtime::Handle> {
    static REGIONS: std::sync::LazyLock<Vec<String>> = std::sync::LazyLock::new(|| {
        std::env::var("ISUREAL_REGION_PRIORITY")
            .unwrap_or_default()
            .split(',')
            .map(str::trim)
            .filter(|region| !region.is_empty())
            .map(str::to_owned)
            .collect()
    });
    static HANDLE: std::sync::OnceLock<tokio::runtime::Handle> = std::sync::OnceLock::new();
    if !REGIONS.iter().any(|candidate| candidate == region) {
        return None;
    }
    Some(
        HANDLE
            .get_or_init(|| {
                let threads = std::env::var("ISUREAL_REGION_PRIORITY_THREADS")
                    .ok()
                    .and_then(|value| value.parse::<usize>().ok())
                    .filter(|threads| *threads > 0)
                    .unwrap_or(2);
                let nice = std::env::var("ISUREAL_REGION_PRIORITY_NICE")
                    .ok()
                    .and_then(|value| value.parse::<i32>().ok())
                    .unwrap_or(-3);
                build_priority_runtime("isureal-region", threads, nice)
            })
            .clone(),
    )
}

/// E945（main）：asia の待受の書き込みを、nice を下げた専用の実行系で処理する（`ISUREAL_ASIA_WRITE_LANE=1`、既定は無効）。
/// E944 の asia の 5 日目〜最終日：友達申請の作成 4,747 件・平均 605ms（PG の関数は 1〜2ms）。地域のプール 19 本が空き 0 の秒に
/// 処理は 340〜756ms で、接続を持つ task が CPU の飽和した主の実行系で番を待つ間（W7）、後ろの書き込みが接続の取得で並ぶ。
/// E923 で欧米の書き込みの後処理を優先の実行系へ移したら承認が 253→160ms になった。asia の書き込みも同じ形で先に走らせ、
/// 接続を握る時間を縮める。処理の中身・プール・状態は変えず、どのスレッドで動くかだけを変える。
/// `ISUREAL_ASIA_WRITE_LANE_THREADS`（既定 2）・`ISUREAL_ASIA_WRITE_LANE_NICE`（既定 -6）。
pub fn asia_write_lane() -> Option<&'static tokio::runtime::Handle> {
    static LANE: std::sync::LazyLock<Option<tokio::runtime::Handle>> =
        std::sync::LazyLock::new(|| {
            (std::env::var("ISUREAL_ASIA_WRITE_LANE").as_deref() == Ok("1")).then(|| {
                let threads = std::env::var("ISUREAL_ASIA_WRITE_LANE_THREADS")
                    .ok()
                    .and_then(|value| value.parse::<usize>().ok())
                    .filter(|threads| *threads > 0)
                    .unwrap_or(2);
                let nice = std::env::var("ISUREAL_ASIA_WRITE_LANE_NICE")
                    .ok()
                    .and_then(|value| value.parse::<i32>().ok())
                    .unwrap_or(-6);
                build_priority_runtime("isureal-awrite", threads, nice)
            })
        });
    LANE.as_ref()
}

/// asia の書き込みの専用の実行系へ移す要求か。GET・HEAD は移さない。投稿の本文（POST /api/posts、最終日の門と本文の枠は
/// 主の実行系が前提）・プロフィール画像の本文・初期化・管理者の操作・内部の経路も移さない
pub fn is_asia_lane_write(method: &Method, path: &str) -> bool {
    !matches!(*method, Method::GET | Method::HEAD)
        && path.starts_with("/api/")
        && !path.starts_with("/api/admin/")
        && path != "/api/initialize"
        && !(*method == Method::POST && path == "/api/posts")
        && !(*method == Method::PUT && path == "/api/me/profile-image")
}

/// 全体の層の最も内側に置く。対象の要求だけを重い読み取りのランタイムへ移し、そのルーターで処理する。
pub async fn bulk_dispatch(
    State(lane): State<Option<Arc<BulkLane>>>,
    req: Request,
    next: Next,
) -> Response {
    let Some(lane) = lane.filter(|lane| {
        is_bulk(req.method(), req.uri().path())
            || (lane.images && is_image_get(req.method(), req.uri().path()) && images_now())
    }) else {
        return next.run(req).await;
    };
    let router = lane.router.clone();
    match lane
        .handle
        .spawn(crate::census::tasks::track(
            &crate::census::tasks::BULK,
            router.oneshot(req),
        ))
        .await
    {
        Ok(Ok(response)) => response,
        Ok(Err(infallible)) => match infallible {},
        Err(err) => match err.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        },
    }
}

#[cfg(test)]
mod tests;
