//! N1′（RjAWmQ/investigator-n1-design.md）：受け口の手元の読みは「到着 − D」以降の持ち主の印で返す（`ISUREAL_N1_LAG_MS`）。
//! 持ち主は asia の待受で受けた成功の書き込みの応答を、処理の後 H（`ISUREAL_N1_HOLD_MS`、H ≥ D）まで返さない。
//! 条件は D ≤ L_min（受け口の時計 − 印の時刻 の最小、時計のずれを含む）。受け口から来た書き込みは応答の片道で L_min を
//! 必ず払うので保留しない。受け口は印を受けるたびに遅れを見張り、D + 1ms を割ったら 10 秒は B の規則（lag 0）に戻す。
//! どちらの env も無ければ従来の B と同じ。撤回は受け口の lag を先に外し、その後に持ち主の hold を外す（逆は整合を壊す）
use std::sync::atomic::{AtomicI64, Ordering::Relaxed};
use std::time::Duration;

use axum::http::Method;
use tokio::time::Instant;

/// 受け口の読みを許す古さ D（µs、未設定・0 で B のまま）
pub(super) static READ_LAG_MICROS: std::sync::LazyLock<i64> = std::sync::LazyLock::new(|| {
    super::env_millis("ISUREAL_N1_LAG_MS").map_or(0, |ms| i64::try_from(ms.saturating_mul(1_000)).unwrap_or(0))
});

/// 持ち主の書き込みの応答の保留 H（未設定・0 で保留しない）。asia の待受にだけ付ける（server/middleware.rs）
pub(crate) static HOLD: std::sync::LazyLock<Option<Duration>> = std::sync::LazyLock::new(|| {
    super::env_millis("ISUREAL_N1_HOLD_MS").map(Duration::from_millis)
});

/// asia の待受の要求に付ける印（dispatch が見る）
#[derive(Clone, Copy)]
pub(crate) struct N1Hold(pub(crate) Duration);

/// この待受に保留を付けるか（持ち主の asia の待受で、H が設定されているときだけ）
pub(crate) fn hold_for_listener(region: &str, owner: bool) -> Option<N1Hold> {
    HOLD.filter(|_| owner && region == "asia").map(N1Hold)
}

/// 保留する書き込みか。ログイン・ログアウトはセッションを地域の権限で持ち、ほかの地域の手元の読みには出ない。
/// 初期化と内部の経路も対象外
pub(super) fn holds(method: &Method, path: &str) -> bool {
    !matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS)
        && path != "/api/auth/login"
        && path != "/api/auth/logout"
        && path != "/api/initialize"
        && !path.starts_with("/_internal/")
}

/// 処理の終わり（handled）から H まで応答を返さない。ACK の待ちにかかった時間は H に含める
pub(super) async fn hold_response(handled: Instant, hold: Duration) {
    let until = handled + hold;
    let now = Instant::now();
    if now >= until {
        crate::phase::N1_WRITE_HOLD_SKIP.record(Duration::ZERO);
        return;
    }
    tokio::time::sleep_until(until).await;
    crate::phase::N1_WRITE_HOLD.record(until - now);
}

/// 印の遅れがこれを割ったら（D + 1ms）B に戻す
const TRIP_MARGIN_MICROS: i64 = 1_000;
/// 印の遅れがこれを割ったら（D + 3ms）WARN を数える
const WARN_MARGIN_MICROS: i64 = 3_000;
/// B に戻したら、この間は D を使わない（その間に割れば延ばす）
const FALLBACK_MICROS: i64 = 10_000_000;
/// 直近にこの間、安全な印を見ていなければ D を使わない（poll の作り・切断の後）
const OBSERVED_WITHIN_MICROS: i64 = 1_000_000;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum MarkLag {
    Off,
    Safe,
    Warn,
    Tripped,
}

/// 受け口の印の遅れの見張り（ch9 の段階の警告）。時刻は受け口の壁時計の µs
pub(crate) struct LagGuard {
    lag: i64,
    last_safe: AtomicI64,
    fallback_until: AtomicI64,
}

impl LagGuard {
    pub(super) const fn new(lag_micros: i64) -> Self {
        Self {
            lag: lag_micros,
            last_safe: AtomicI64::new(i64::MIN),
            fallback_until: AtomicI64::new(i64::MIN),
        }
    }

    /// 印を受けた時刻と印の時刻で、条件 D ≤ L を確かめる。印を当てる前に呼ぶ（割れた印で D を使わせない）
    pub(super) fn observe(&self, received: i64, as_of: i64) -> MarkLag {
        if self.lag == 0 {
            return MarkLag::Off;
        }
        let lag = received.saturating_sub(as_of);
        if lag < self.lag.saturating_add(TRIP_MARGIN_MICROS) {
            let previous = self
                .fallback_until
                .fetch_max(received.saturating_add(FALLBACK_MICROS), Relaxed);
            crate::phase::N1_LAG_TRIP.record(Duration::ZERO);
            if previous < received {
                crate::logger::warn(&format!(
                    "n1 lag guard: mark lag {}us < lag {}us + {TRIP_MARGIN_MICROS}us, falling back to lag 0 for 10s",
                    lag, self.lag
                ));
            }
            return MarkLag::Tripped;
        }
        self.last_safe.fetch_max(received, Relaxed);
        if lag < self.lag.saturating_add(WARN_MARGIN_MICROS) {
            crate::phase::N1_LAG_WARN.record(Duration::ZERO);
            MarkLag::Warn
        } else {
            MarkLag::Safe
        }
    }

    /// いま使ってよい D（µs）。B に戻している間・安全な印を直近に見ていないときは 0
    pub(super) fn lag_at(&self, now: i64) -> i64 {
        if self.lag == 0
            || now < self.fallback_until.load(Relaxed)
            || now.saturating_sub(self.last_safe.load(Relaxed)) > OBSERVED_WITHIN_MICROS
        {
            0
        } else {
            self.lag
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const D: i64 = 45_000;

    #[test]
    fn lag_needs_a_recent_safe_mark() {
        let guard = LagGuard::new(D);
        assert_eq!(guard.lag_at(10_000_000), 0, "no mark observed yet");
        assert_eq!(guard.observe(10_000_000, 10_000_000 - 50_000), MarkLag::Safe);
        assert_eq!(guard.lag_at(10_000_000), D);
        assert_eq!(guard.lag_at(11_000_000), D);
        assert_eq!(guard.lag_at(11_000_001), 0, "marks stopped (poll mode or disconnected)");
    }

    #[test]
    fn a_mark_faster_than_lag_plus_margin_falls_back_for_ten_seconds() {
        let guard = LagGuard::new(D);
        let t = 20_000_000;
        assert_eq!(guard.observe(t, t - 47_000), MarkLag::Warn);
        assert_eq!(guard.lag_at(t), D);
        assert_eq!(guard.observe(t + 5_000, t + 5_000 - 45_999), MarkLag::Tripped);
        assert_eq!(guard.lag_at(t + 5_000), 0);
        assert_eq!(guard.observe(t + 6_000, t + 6_000 - 50_000), MarkLag::Safe);
        assert_eq!(guard.lag_at(t + 6_000), 0, "still inside the fallback window");
        assert_eq!(guard.observe(t + 5_000 + FALLBACK_MICROS, t + 5_000 + FALLBACK_MICROS - 50_000), MarkLag::Safe);
        assert_eq!(guard.lag_at(t + 5_000 + FALLBACK_MICROS), D, "recovered after 10s of safe marks");
    }

    #[test]
    fn a_later_trip_extends_the_fallback() {
        let guard = LagGuard::new(D);
        let t = 30_000_000;
        assert_eq!(guard.observe(t, t - 40_000), MarkLag::Tripped);
        assert_eq!(guard.observe(t + 9_000_000, t + 9_000_000 - 45_500), MarkLag::Tripped);
        assert_eq!(guard.observe(t + 10_500_000, t + 10_500_000 - 50_000), MarkLag::Safe);
        assert_eq!(guard.lag_at(t + 10_500_000), 0);
        assert_eq!(guard.observe(t + 19_000_000, t + 19_000_000 - 50_000), MarkLag::Safe);
        assert_eq!(guard.lag_at(t + 19_000_000), D);
    }

    #[test]
    fn disabled_guard_never_lags() {
        let guard = LagGuard::new(0);
        assert_eq!(guard.observe(1_000_000, 0), MarkLag::Off);
        assert_eq!(guard.lag_at(1_000_000), 0);
    }

    #[test]
    fn only_successful_user_writes_on_the_asia_listener_are_held() {
        assert!(holds(&Method::POST, "/api/posts"));
        assert!(holds(&Method::POST, "/api/friend-requests"));
        assert!(holds(&Method::PATCH, "/api/me"));
        assert!(holds(&Method::DELETE, "/api/posts/p1"));
        assert!(holds(&Method::PUT, "/api/follows/u1"));
        assert!(!holds(&Method::GET, "/api/me"));
        assert!(!holds(&Method::HEAD, "/api/me"));
        assert!(!holds(&Method::POST, "/api/auth/login"));
        assert!(!holds(&Method::POST, "/api/auth/logout"));
        assert!(!holds(&Method::POST, "/api/initialize"));
        assert!(!holds(&Method::POST, "/_internal/session/import"));
    }

    #[tokio::test(start_paused = true)]
    async fn hold_counts_time_already_spent_waiting_for_acks() {
        let handled = Instant::now();
        hold_response(handled, Duration::from_millis(45)).await;
        assert_eq!(handled.elapsed(), Duration::from_millis(45));
        let handled = Instant::now();
        tokio::time::sleep(Duration::from_millis(60)).await;
        let after_ack = Instant::now();
        hold_response(handled, Duration::from_millis(45)).await;
        assert_eq!(after_ack.elapsed(), Duration::ZERO, "an ACK wait longer than H adds nothing");
    }
}
