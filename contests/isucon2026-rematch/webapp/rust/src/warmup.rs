//! W4：初期化の後に、登録された全プールの接続で `isureal_warmup()` を 1 回ずつ呼ぶ。
//! 新しい接続の関数の初回（PL/pgSQL の読み込みと文の計画）は 3.5〜7.9ms、温まった後は 0.2〜0.4ms で、
//! 初期化のたびに計画が捨てられるので、山（5 日目）の前に払わせる。関数は例外で書き込みを全て取り消す（002-indexes.sql）。
//! `ISUREAL_PG_WARMUP=1` のときだけ動く（既定は無効）。`ISUREAL_PG_WARMUP_CONNS` でプールごとの接続数の上限、
//! `ISUREAL_PG_WARMUP_PARALLEL`（既定 8）で同時に流す本数を決める。

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::Semaphore;

fn enabled() -> bool {
    std::env::var("ISUREAL_PG_WARMUP").is_ok_and(|value| value == "1")
}

fn env_u32(name: &str, default: u32) -> u32 {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

/// 初期化の応答を待たせないよう裏で動かす
pub fn spawn_after_initialize() {
    if !enabled() {
        return;
    }
    tokio::spawn(async {
        let started = Instant::now();
        let mut total = 0usize;
        let mut failed = 0usize;
        for (name, pool) in crate::phase::registered_pools() {
            let (warmed, bad) = warm_pool(&pool).await;
            total += warmed;
            failed += bad;
            crate::logger::info(&format!(
                "pg_warmup pool={name} warmed={warmed} failed={bad} at_ms={}",
                started.elapsed().as_millis()
            ));
        }
        crate::logger::info(&format!(
            "pg_warmup done connections={total} failed={failed} total_ms={}",
            started.elapsed().as_millis()
        ));
    });
}

/// プールの上限まで接続を同時に持って（別々の接続になるように）、それぞれで 1 回呼ぶ。返り値は（成功, 失敗）
async fn warm_pool(pool: &sqlx::PgPool) -> (usize, usize) {
    let limit = pool
        .options()
        .get_max_connections()
        .min(env_u32("ISUREAL_PG_WARMUP_CONNS", u32::MAX)) as usize;
    let mut held = Vec::with_capacity(limit);
    while held.len() < limit {
        match tokio::time::timeout(Duration::from_secs(2), pool.acquire()).await {
            Ok(Ok(conn)) => held.push(conn),
            _ => break,
        }
    }
    let gate = Arc::new(Semaphore::new(env_u32("ISUREAL_PG_WARMUP_PARALLEL", 8).max(1) as usize));
    let mut tasks = Vec::with_capacity(held.len());
    for mut conn in held {
        let gate = gate.clone();
        tasks.push(tokio::spawn(async move {
            let _permit = gate.acquire_owned().await.ok();
            let result: Result<String, sqlx::Error> = sqlx::query_scalar("SELECT isureal_warmup()")
                .fetch_one(&mut *conn)
                .await;
            match result {
                Ok(code) if code == "ok" => true,
                Ok(code) => {
                    crate::logger::warn(&format!("pg_warmup unexpected result: {code}"));
                    false
                }
                Err(err) => {
                    crate::logger::warn(&format!("pg_warmup failed: {err}"));
                    false
                }
            }
        }));
    }
    let mut ok = 0;
    let mut bad = 0;
    for task in tasks {
        if task.await.unwrap_or(false) {
            ok += 1;
        } else {
            bad += 1;
        }
    }
    (ok, bad)
}

#[cfg(test)]
mod tests;
