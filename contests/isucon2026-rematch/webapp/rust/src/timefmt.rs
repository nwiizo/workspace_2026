use chrono::{DateTime, NaiveDate, TimeDelta, Utc};
use serde::Serializer;

pub fn rfc3339_nano<S: Serializer>(t: &DateTime<Utc>, serializer: S) -> Result<S::Ok, S::Error> {
    let mut buf = [0u8; RFC3339_NANO_MAX];
    match write_rfc3339_nano(t, &mut buf) {
        // 書いたのは ASCII の数字と区切りだけ
        Some(len) => serializer.serialize_str(std::str::from_utf8(&buf[..len]).unwrap_or_default()),
        None => serializer.serialize_str(&format_rfc3339_nano_slow(t)),
    }
}

/// "2026-11-09T13:38:26.123456789Z" の最大長
const RFC3339_NANO_MAX: usize = 30;

/// E576（E571 の asia1 の perf：chrono の StrftimeItems 0.39%。応答の JSON の時刻は全部ここを通り、毎回 strftime の解釈・
/// format!・String の確保をしていた）：数字を固定の領域に直接書く。年が 0〜9999 の外なら None（従来の書式へ）。
/// 出力は従来と同じ（`%Y-%m-%dT%H:%M:%S`、ナノ秒は 0 なら省き、末尾の 0 を削る、最後に Z）
fn write_rfc3339_nano(t: &DateTime<Utc>, buf: &mut [u8; RFC3339_NANO_MAX]) -> Option<usize> {
    use chrono::{Datelike, Timelike};
    let year = u32::try_from(t.year()).ok().filter(|year| *year <= 9999)?;
    fn two(buf: &mut [u8], at: usize, value: u32) {
        buf[at] = b'0' + (value / 10) as u8;
        buf[at + 1] = b'0' + (value % 10) as u8;
    }
    buf[0] = b'0' + (year / 1000) as u8;
    buf[1] = b'0' + (year / 100 % 10) as u8;
    two(buf, 2, year % 100);
    buf[4] = b'-';
    two(buf, 5, t.month());
    buf[7] = b'-';
    two(buf, 8, t.day());
    buf[10] = b'T';
    two(buf, 11, t.hour());
    buf[13] = b':';
    two(buf, 14, t.minute());
    buf[16] = b':';
    // 閏秒（nanosecond が 10 億以上）は従来の書式に任せる
    let nanos = t.timestamp_subsec_nanos();
    if nanos >= 1_000_000_000 {
        return None;
    }
    two(buf, 17, t.second());
    let mut len = 19;
    if nanos != 0 {
        buf[len] = b'.';
        let mut digits = [0u8; 9];
        let mut rest = nanos;
        for digit in digits.iter_mut().rev() {
            *digit = b'0' + (rest % 10) as u8;
            rest /= 10;
        }
        let keep = 9 - digits.iter().rev().take_while(|digit| **digit == b'0').count();
        buf[len + 1..len + 1 + keep].copy_from_slice(&digits[..keep]);
        len += 1 + keep;
    }
    buf[len] = b'Z';
    Some(len + 1)
}

pub fn format_rfc3339_nano(t: &DateTime<Utc>) -> String {
    let mut buf = [0u8; RFC3339_NANO_MAX];
    match write_rfc3339_nano(t, &mut buf) {
        Some(len) => String::from_utf8_lossy(&buf[..len]).into_owned(),
        None => format_rfc3339_nano_slow(t),
    }
}

/// 従来の書式（年が 0〜9999 の外のときだけ使う。試験の基準でもある）
fn format_rfc3339_nano_slow(t: &DateTime<Utc>) -> String {
    let mut value = t.format("%Y-%m-%dT%H:%M:%S").to_string();
    let nanos = t.timestamp_subsec_nanos();
    if nanos != 0 {
        value.push('.');
        value.push_str(format!("{nanos:09}").trim_end_matches('0'));
    }
    value.push('Z');
    value
}

pub fn parse_rfc3339(value: &str) -> Option<DateTime<Utc>> {
    let s = value.as_bytes();
    if s.len() < "2006-01-02T15:04:05".len() {
        return None;
    }
    if !(s[4] == b'-' && s[7] == b'-' && s[10] == b'T' && s[13] == b':' && s[16] == b':') {
        return None;
    }
    let year = parse_uint(&s[0..4], 0, 9999)?;
    let month = parse_uint(&s[5..7], 1, 12)?;
    let day = parse_uint(&s[8..10], 1, 31)?;
    let hour = parse_uint(&s[11..13], 0, 23)?;
    let minute = parse_uint(&s[14..16], 0, 59)?;
    let second = parse_uint(&s[17..19], 0, 59)?;
    let mut rest = &s[19..];

    let mut nanos = 0;
    if rest.len() >= 2 && rest[0] == b'.' && rest[1].is_ascii_digit() {
        let digits = rest[1..].iter().take_while(|c| c.is_ascii_digit()).count();
        nanos = rest[1..1 + digits]
            .iter()
            .chain(std::iter::repeat(&b'0'))
            .take(9)
            .fold(0, |nanos, c| nanos * 10 + (c - b'0') as u32);
        rest = &rest[1 + digits..];
    }

    let date = NaiveDate::from_ymd_opt(year as i32, month, day)?;
    let t = date
        .and_hms_nano_opt(hour, minute, second, nanos)?
        .and_utc();
    if rest == b"Z" {
        return Some(t);
    }
    if rest.len() != "-07:00".len() || !((rest[0] == b'-' || rest[0] == b'+') && rest[3] == b':') {
        return None;
    }
    let zone_hour = parse_uint(&rest[1..3], 0, 23)?;
    let zone_minute = parse_uint(&rest[4..6], 0, 59)?;
    let mut zone_offset = TimeDelta::seconds(((zone_hour * 60 + zone_minute) * 60) as i64);
    if rest[0] == b'-' {
        zone_offset = -zone_offset;
    }
    Some(t - zone_offset)
}

pub fn parse_date_only(value: &str) -> Option<NaiveDate> {
    let s = value.as_bytes();
    if s.len() != "2006-01-02".len() || s[4] != b'-' || s[7] != b'-' {
        return None;
    }
    NaiveDate::from_ymd_opt(
        parse_uint(&s[0..4], 0, 9999)? as i32,
        parse_uint(&s[5..7], 1, 12)?,
        parse_uint(&s[8..10], 1, 31)?,
    )
}

pub fn parse_year_month(value: &str) -> Option<NaiveDate> {
    let s = value.as_bytes();
    if s.len() != "2006-01".len() || s[4] != b'-' {
        return None;
    }
    NaiveDate::from_ymd_opt(
        parse_uint(&s[0..4], 0, 9999)? as i32,
        parse_uint(&s[5..7], 1, 12)?,
        1,
    )
}

fn parse_uint(s: &[u8], minimum: u32, maximum: u32) -> Option<u32> {
    if !s.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let value = s.iter().fold(0, |value, c| value * 10 + (c - b'0') as u32);
    (minimum..=maximum).contains(&value).then_some(value)
}

#[cfg(test)]
mod fast_format_tests {
    use super::*;
    use chrono::TimeZone;

    // E576：手書きの書式は従来の strftime の書式と同じ文字列になる（ナノ秒の末尾 0 の削り・0 の省略・年の 4 桁の 0 埋め）
    #[test]
    fn fast_rfc3339_matches_the_strftime_format() {
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut cases = vec![
            Utc.with_ymd_and_hms(2026, 11, 9, 13, 38, 26).unwrap(),
            Utc.with_ymd_and_hms(1, 1, 1, 0, 0, 0).unwrap(),
            Utc.with_ymd_and_hms(999, 12, 31, 23, 59, 59).unwrap(),
            Utc.with_ymd_and_hms(9999, 12, 31, 23, 59, 59).unwrap(),
        ];
        for nanos in [1, 10, 100_000_000, 120_000_000, 123_456_789, 999_999_999, 500] {
            cases.push(Utc.timestamp_opt(1_794_312_000, nanos).unwrap());
        }
        for _ in 0..20_000 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            let secs = (seed % 253_402_300_799) as i64;
            let nanos = (seed >> 20) as u32 % 1_000_000_000;
            let nanos = if seed.is_multiple_of(3) { nanos / 1000 * 1000 } else { nanos };
            cases.push(Utc.timestamp_opt(secs, nanos).unwrap());
        }
        for t in cases {
            assert_eq!(format_rfc3339_nano(&t), format_rfc3339_nano_slow(&t), "{t:?}");
            let json = serde_json::to_string(&Wrapper(t)).unwrap();
            assert_eq!(json, format!("\"{}\"", format_rfc3339_nano_slow(&t)));
        }
    }

    struct Wrapper(DateTime<Utc>);
    impl serde::Serialize for Wrapper {
        fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
            rfc3339_nano(&self.0, serializer)
        }
    }
}
