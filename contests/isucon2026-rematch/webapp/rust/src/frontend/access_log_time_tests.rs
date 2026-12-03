use super::*;
use chrono::{DateTime, NaiveDate, Utc};

fn legacy_time(time: DateTime<Utc>) -> String {
    time.format("%Y-%m-%dT%H:%M:%S+00:00").to_string()
}

fn line(time: &str, status: u16, method: &Method, uri: &str) -> String {
    ltsv_line(
        time,
        status,
        method,
        uri,
        Duration::from_micros(31_400),
        Some(515_123),
        "JP",
        "203.0.113.9",
        "0",
    )
}

#[test]
fn access_log_time_and_complete_lines_match_previous_format() {
    let mut times = vec![DateTime::<Utc>::MIN_UTC, DateTime::<Utc>::MAX_UTC];
    for year in [-1, 0, 1, 1900, 1970, 2000, 2026, 9999, 10000] {
        for (month, day) in [(1, 1), (2, 28), (2, 29), (12, 31)] {
            let Some(date) = NaiveDate::from_ymd_opt(year, month, day) else {
                continue;
            };
            for (hour, minute, second, nanos) in [
                (0, 0, 0, 0),
                (12, 34, 56, 123_456_789),
                (23, 59, 59, 999_999_999),
                (23, 59, 59, 1_000_000_000),
                (23, 59, 59, 1_999_999_999),
            ] {
                times.push(
                    date.and_hms_nano_opt(hour, minute, second, nanos)
                        .unwrap()
                        .and_utc(),
                );
            }
        }
    }
    for time in times {
        let old = legacy_time(time);
        let new = access_log_time(time);
        assert_eq!(new, old, "{time:?}");
        for (status, method, uri) in [
            (200, Method::GET, "/api/memories?cursor=abc"),
            (401, Method::POST, "/api/auth/login"),
            (403, Method::PUT, "/api/me/profile-image"),
            (403, Method::GET, "/api/images/abc?exp=1&sig=x"),
        ] {
            assert_eq!(
                line(&new, status, &method, uri),
                line(&old, status, &method, uri)
            );
        }
    }
}

#[test]
#[ignore = "manual release comparison; no DB or network"]
fn access_log_time_release_comparison() {
    use std::hint::black_box;

    let times: Vec<_> = (0..512)
        .map(|i| DateTime::from_timestamp(1_794_300_000 + i, 123_456_789).unwrap())
        .collect();
    let measure = |format_time: fn(DateTime<Utc>) -> String, complete: bool| {
        let start = Instant::now();
        for i in 0..100_000 {
            let time = format_time(black_box(times[i % times.len()]));
            if complete {
                black_box(line(
                    &time,
                    200,
                    &Method::GET,
                    "/api/images/abc?exp=1&sig=x",
                ));
            } else {
                black_box(time);
            }
        }
        start.elapsed().as_nanos() / 100_000
    };
    for complete in [false, true] {
        for round in 0..7 {
            let (before, after) = if round % 2 == 0 {
                (
                    measure(legacy_time, complete),
                    measure(access_log_time, complete),
                )
            } else {
                let after = measure(access_log_time, complete);
                (measure(legacy_time, complete), after)
            };
            eprintln!(
                "access_log_time complete={complete} round={round} before_ns={before} after_ns={after}"
            );
        }
    }
}
