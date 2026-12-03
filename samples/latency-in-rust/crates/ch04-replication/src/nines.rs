//! Downtime allowed by an availability target, as in table 4.1.
//!
//! A month is 1/12 of a 365.25-day year, which is what the table's figures
//! (73.05 hours per month at 90%) correspond to.

use std::time::Duration;

const DAY_SECS: f64 = 86_400.0;
const YEAR_SECS: f64 = 365.25 * DAY_SECS;
const MONTH_SECS: f64 = YEAR_SECS / 12.0;

/// Allowed downtime per day, month, and year for `nines` nines (1 = 90%).
pub fn downtime(nines: u32) -> [Duration; 3] {
    let unavailable = 10f64.powi(-i32::try_from(nines).unwrap_or(i32::MAX));
    [DAY_SECS, MONTH_SECS, YEAR_SECS].map(|period| Duration::from_secs_f64(period * unavailable))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(actual: Duration, expected_secs: f64) -> bool {
        (actual.as_secs_f64() - expected_secs).abs() / expected_secs < 0.005
    }

    #[test]
    fn matches_table_4_1() {
        let [day, month, year] = downtime(1);
        assert!(close(day, 2.4 * 3_600.0));
        assert!(close(month, 73.05 * 3_600.0));
        assert!(close(year, 36.53 * DAY_SECS));
        let [day, month, year] = downtime(3);
        assert!(close(day, 1.44 * 60.0));
        assert!(close(month, 43.83 * 60.0));
        assert!(close(year, 8.77 * 3_600.0));
        let [day, month, year] = downtime(5);
        assert!(close(day, 0.864));
        assert!(close(month, 26.3));
        assert!(close(year, 5.26 * 60.0));
    }
}
