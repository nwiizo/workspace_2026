// 割り当てが多いので mimalloc を使う（census の alloc= のために大きさの区分ごとに数える包みを通す。既定は数えない）
#[global_allocator]
static GLOBAL: isureal::census::alloc::CountingAlloc = isureal::census::alloc::CountingAlloc;

#[cfg(feature = "pgo")]
mod pgo;

// 2026-09-23

// ISUREAL_SERVERS="0.0.0.0:8080=asia,127.0.0.1:8081=europe" のように指定すると、
// 1プロセスで地域ごとの待受を持つ（署名キャッシュとランタイムを共有する）。
// 未指定なら ISUREAL_LISTEN（既定 0.0.0.0:8080）と ISUREAL_REGION で1つだけ待ち受ける。
// X5：1つの地域を複数の address で待つときは `+` で並べる（"0.0.0.0:80+0.0.0.0:8080=asia"。同じ Router・プール・状態を共有し、
// nginx を外したあとも 127.0.0.1:8080 の確認（deploy.sh）が従来どおり動く）
#[tokio::main]
async fn main() {
    isureal::census::alloc::enable_from_env();
    #[cfg(feature = "pgo")]
    pgo::start().expect("PGO signal listener failed");
    if std::env::var("ISUREAL_BLOB_SERVICE").is_ok_and(|value| value == "1") {
        isureal::image_blob::start_service()
            .await
            .expect("blob service failed");
        return;
    }
    if std::env::var("ISUREAL_BLOB_BACKFILL").is_ok_and(|value| value == "1") {
        isureal::image_blob::backfill()
            .await
            .expect("blob backfill failed");
        return;
    }
    let servers = std::env::var("ISUREAL_SERVERS").unwrap_or_default();
    let mut tasks = Vec::new();
    if servers.is_empty() {
        let listen = std::env::var("ISUREAL_LISTEN").unwrap_or_else(|_| "0.0.0.0:8080".to_owned());
        tasks.push((vec![listen], isureal::config_from_env()));
    } else {
        for entry in servers.split(',').filter(|entry| !entry.is_empty()) {
            let Some((listen, region)) = entry.split_once('=') else {
                panic!("invalid ISUREAL_SERVERS entry: {entry}");
            };
            let mut config = isureal::config_from_env();
            config.region = region.to_owned();
            let addresses: Vec<String> = listen
                .split('+')
                .filter(|address| !address.is_empty())
                .map(str::to_owned)
                .collect();
            assert!(
                !addresses.is_empty(),
                "invalid ISUREAL_SERVERS entry: {entry}"
            );
            tasks.push((addresses, config));
        }
    }
    // 段階時間の集計（1秒ごとに1行、ISUREAL_PHASE_LOG=0 で出力しない）
    isureal::phase::spawn_reporter();
    isureal::sign_site::spawn_reporter();
    // 欧米のhandlerだけでなく、HTTPと地域DBのI/O登録も既存の優先runtimeへ置く。
    let priority_io = std::env::var("ISUREAL_REGION_PRIORITY_IO").as_deref() == Ok("1");
    let mut handles = Vec::new();
    for (addresses, config) in tasks {
        let runtime = priority_io
            .then(|| isureal::lane::region_priority(&config.region))
            .flatten();
        let server = match runtime.as_ref() {
            Some(runtime) => isureal::lane::spawn_on(Some(runtime), isureal::new_server(config))
                .await
                .unwrap_or_else(|err| std::panic::resume_unwind(err.into_panic())),
            None => isureal::new_server(config).await,
        };
        for listen in addresses {
            let server = server.clone();
            handles.push(isureal::lane::spawn_on(runtime.as_ref(), async move {
                if let Err(err) = isureal::start(server, &listen).await {
                    panic!("failed to start server {listen}: {err}");
                }
            }));
        }
    }
    for handle in handles {
        if let Err(err) = handle.await {
            std::panic::resume_unwind(err.into_panic());
        }
    }
}
