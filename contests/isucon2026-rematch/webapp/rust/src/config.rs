use std::env;

use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};

#[derive(Debug, Clone)]
pub struct Config {
    pub region: String,
    pub db_host: String,
    pub db_port: String,
    pub db_user: String,
    pub db_password: String,
    pub db_name: String,
    pub log_level: String,
}

pub fn config_from_env() -> Config {
    Config {
        region: env_or_default("ISUREAL_REGION", "asia"),
        db_host: env_or_default("ISUREAL_DB_HOST", "127.0.0.1"),
        db_port: env_or_default("ISUREAL_DB_PORT", "5432"),
        db_user: env_or_default("ISUREAL_DB_USER", "isureal"),
        db_password: env_or_default("ISUREAL_DB_PASSWORD", "isureal"),
        db_name: env_or_default("ISUREAL_DB_NAME", "isureal"),
        log_level: env_or_default("ISUREAL_LOG_LEVEL", "debug"),
    }
}

const USER_PASSWORD: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~')
    .remove(b'$')
    .remove(b'&')
    .remove(b'+')
    .remove(b',')
    .remove(b';')
    .remove(b'=');

const PATH: &AsciiSet = &USER_PASSWORD.remove(b'/').remove(b':').remove(b'@');

impl Config {
    pub fn database_dsn(&self) -> String {
        let host = if self.db_host.contains(':') {
            format!("[{}]:{}", self.db_host, self.db_port)
        } else {
            format!("{}:{}", self.db_host, self.db_port)
        };
        let dsn = format!(
            "postgres://{}:{}@{}/{}",
            utf8_percent_encode(&self.db_user, USER_PASSWORD),
            utf8_percent_encode(&self.db_password, USER_PASSWORD),
            host,
            utf8_percent_encode(&self.db_name, PATH),
        );
        // ISUREAL_DB_SSLMODE（例 disable）で接続の TLS を切り替える。未指定なら従来どおり
        match env::var("ISUREAL_DB_SSLMODE") {
            Ok(mode) if !mode.is_empty() => format!("{dsn}?sslmode={mode}"),
            _ => dsn,
        }
    }
}

fn env_or_default(key: &str, default_value: &str) -> String {
    match env::var(key) {
        Ok(value) if !value.is_empty() => value,
        _ => default_value.to_owned(),
    }
}

/// `ISUREAL_STATE_OWNER=1` で、このプロセスが3地域すべてを持つときに有効にする
pub fn state_owner_wanted() -> bool {
    if std::env::var("ISUREAL_STATE_OWNER").as_deref() != Ok("1") {
        return false;
    }
    let servers = std::env::var("ISUREAL_SERVERS").unwrap_or_default();
    let regions: std::collections::HashSet<&str> = servers
        .split(',')
        .filter_map(|entry| entry.split_once('=').map(|(_, region)| region))
        .collect();
    let all = ["asia", "europe", "america"]
        .iter()
        .all(|region| regions.contains(region));
    if !all {
        crate::logger::warn("ISUREAL_STATE_OWNER needs ISUREAL_SERVERS with asia, europe and america");
    }
    all
}
