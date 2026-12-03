use std::str::FromStr;

use bigdecimal::BigDecimal;

macro_rules! args {
    ($($arg:expr),* $(,)?) => {{
        let mut args = sqlx::postgres::PgArguments::default();
        $(sqlx::Arguments::add(&mut args, $arg).map_err(|err| anyhow::anyhow!(err))?;)*
        args
    }};
}
pub(crate) use args;

pub fn in_placeholders(start: usize, count: usize) -> String {
    (start..start + count)
        .map(|i| format!("${i}"))
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn numeric_to_f64(value: Option<BigDecimal>) -> Option<f64> {
    value.and_then(|value| value.to_string().parse().ok())
}

pub fn f64_to_numeric(value: Option<f64>) -> Option<BigDecimal> {
    value.and_then(|value| BigDecimal::from_str(&value.to_string()).ok())
}

/// 延長戦 15：欧米の履歴の複製が Memories・export だけを手元の PG18（初期データ）から読むための接続。
/// `ISUREAL_HISTORY_DB_HOST`（例 127.0.0.1）があるプロセスだけが作る。ほかの読み書き（IP BAN の一覧・利用者など）は
/// 従来どおり正の DB（asia2）を使う（v3 までは process 全体の DB を手元に向けたので、IP BAN の一覧が空だった）
static HISTORY_DB: std::sync::OnceLock<sqlx::PgPool> = std::sync::OnceLock::new();

pub fn set_history_db(pool: sqlx::PgPool) {
    let _ = HISTORY_DB.set(pool);
}

pub fn history_db(default: &sqlx::PgPool) -> &sqlx::PgPool {
    HISTORY_DB.get().unwrap_or(default)
}

/// 手元の履歴の DB があるとき（欧米の履歴の複製）だけ Some
pub fn history_db_opt() -> Option<&'static sqlx::PgPool> {
    HISTORY_DB.get()
}
